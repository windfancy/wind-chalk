//! 工具调度、元工具、白板/子代理内部工具与审批门接线。

use super::*;

/// 延迟加载工具的发现与调用元工具名。
pub const TOOL_LIST_TOOL: &str = "tool_list";
pub const TOOL_SEARCH_TOOL: &str = "tool_search";
pub const TOOL_CALL_TOOL: &str = "tool_call";
/// 按需资源工具名（技能正文 / 历史记忆）。
pub const SKILL_TOOL: &str = "skill";
pub const MEMORY_SEARCH_TOOL: &str = "memory_search";

/// 工具执行后的循环信号。
pub(super) enum ToolSignal {
    Continue,
    /// 循环提醒（延迟到本轮全部工具结果落库后再插入内存 user 消息，避免打断工具配对）。
    Notice(String),
    Pause { signature: String },
    Fail { signature: String },
}

fn is_disabled(spec: &RunSpec, name: &str) -> bool {
    spec.disabled_tools.iter().any(|item| item == name)
}

/// 按意图检索内置工具（元数据 + 关键参数），返回 `(文本, 是否成功)`。
fn tool_search_text(spec: &RunSpec, arguments: &str) -> (String, bool) {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(6)
        .clamp(1, 20) as usize;
    if query.is_empty() {
        return (
            "tool_search 需要 query（如：端口扫描 / 安全头 / 证据 / 报告）".to_string(),
            false,
        );
    }
    let hits = spec.tools.search(query, limit);
    if hits.is_empty() {
        return (
            format!("没有匹配「{query}」的内置工具；可用 tool_list 查看完整目录。"),
            true,
        );
    }
    let mut out = format!("按意图「{query}」检索到 {} 个工具：\n", hits.len());
    for (meta, tool_spec) in hits {
        out.push_str(&wc_tools::catalog::render_brief(meta));
        out.push('\n');
        let required: Vec<String> = tool_spec
            .parameters
            .get("required")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let props: Vec<String> = tool_spec
            .parameters
            .get("properties")
            .and_then(Value::as_object)
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();
        if !required.is_empty() {
            out.push_str(&format!("  必填参数：{}\n", required.join(", ")));
        }
        if !props.is_empty() {
            out.push_str(&format!("  全部参数：{}\n", props.join(", ")));
        }
    }
    out.push_str("调用方式：经 tool_call {\"name\":\"工具名\",\"arguments\":{...}}，或已激活时直接调用；不要用 shell 命令替代。\n");
    (out, true)
}

/// 渲染延迟加载工具目录或单个工具详情，返回 `(文本, 是否成功)`。
fn tool_list_text(spec: &RunSpec, arguments: &str) -> (String, bool) {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    if let Some(name) = args.get("name").and_then(Value::as_str) {
        let Some(tool_spec) = spec.tools.spec_by_name(name) else {
            return (format!("未知工具：{name}"), false);
        };
        let mut out = format!(
            "名称：{}\n描述：{}\n参数 schema：{}\n",
            tool_spec.name, tool_spec.description, tool_spec.parameters
        );
        if let Some(entry) = spec.tool_manifest.iter().find(|entry| entry.name == name) {
            let detail = crate::prompt::render_tool_manifest(std::slice::from_ref(entry));
            if !detail.is_empty() {
                out.push_str(&format!("用法说明：\n{detail}\n"));
            }
        }
        return (out, true);
    }
    let names = spec.tools.deferred_names();
    if names.is_empty() {
        return ("当前没有延迟加载的工具。".to_string(), true);
    }
    let mut out = String::from(
        "延迟加载工具目录（用 tool_search 按意图检索，用 tool_list {\"name\":\"工具名\"} 查看参数与用法，用 tool_call 调用）：\n",
    );
    for name in names {
        let desc = spec
            .tools
            .spec_by_name(&name)
            .map(|spec| {
                let first = spec.description.lines().next().unwrap_or("").trim();
                first.chars().take(60).collect::<String>()
            })
            .unwrap_or_default();
        let category = spec
            .tools
            .meta(&name)
            .map(|meta| format!("[{}] ", meta.category))
            .unwrap_or_default();
        if desc.is_empty() {
            out.push_str(&format!("- {category}{name}\n"));
        } else {
            out.push_str(&format!("- {category}{name}：{desc}\n"));
        }
    }
    (out, true)
}

/// 内部/元工具收尾所需的审计上下文（避免函数参数过多）。
struct InternalAudit<'a> {
    actor: &'a str,
    workdir_text: &'a str,
    record_id: Option<&'a str>,
}

/// 统一的内部/元工具结果处理：写审计（running→终态）、发通道事件、落库并回给模型、循环检测。
async fn finish_internal_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    output: &str,
    ok: bool,
    audit: InternalAudit<'_>,
) -> ToolSignal {
    let InternalAudit {
        actor,
        workdir_text,
        record_id,
    } = audit;
    let status = if ok {
        ToolStatus::Ok
    } else {
        ToolStatus::Failed
    };
    let error_code = (!ok).then_some(ErrorCode::ToolArgs);
    if let Some(record_id) = record_id {
        let _ = spec
            .store
            .finish_tool_call(record_id, status.as_str(), Some(0), None, None)
            .await;
    }
    publish(
        spec,
        Channel::Execution,
        "tool.result",
        "execution_manager",
        json!({
            "tool_call_id": call.id,
            "tool_name": call.name,
            "status": status.as_str(),
            "summary": truncate_text(output, 400),
            "output_bytes": output.len(),
            "truncated": false,
            "duration_ms": 0,
            "error_code": error_code.map(|code| code.as_str()),
            "evidence_id": Value::Null,
            "internal": true,
            "actor": actor,
        }),
    );
    let content = MessageContent::tool_result_named(&call.id, &call.name, output);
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
        tracing::warn!(%error, "内部工具结果落库失败");
    }
    messages.push(ChatMessage {
        role: Role::Tool,
        content: output.to_string(),
        tool_calls: Vec::new(),
        tool_call_id: Some(call.id.clone()),
        tool_name: Some(call.name.clone()),
    });
    observe_loop(spec, call, output, workdir_text).unwrap_or(ToolSignal::Continue)
}

/// 元工具结果（目录/元数据，不是不可信工具输出）。
async fn push_meta_tool_result(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    text: &str,
    ok: bool,
    record_id: Option<&str>,
) -> ToolSignal {
    let workdir_text = spec.workdir.to_string_lossy().to_string();
    let audit = InternalAudit {
        actor: "tool_meta",
        workdir_text: &workdir_text,
        record_id,
    };
    finish_internal_tool(spec, messages, call, text, ok, audit).await
}

/// 循环检测：同签名 + 同结果连续重复（所有工具一视同仁，包括内部/元工具）。
fn observe_loop(
    spec: &RunSpec,
    call: &wc_llm::ToolCall,
    output: &str,
    workdir_text: &str,
) -> Option<ToolSignal> {
    if spec.loop_threshold == 0 {
        return None;
    }
    let verdict = {
        let mut loops = match spec.loops.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let verdict = loops.observe(
            &call.name,
            &json!({ "arguments": call.arguments }),
            workdir_text,
            output,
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
    }?;
    let (signature, fresh, count) = verdict;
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
                return Some(ToolSignal::Notice(
                    "你刚才重复了同一个调用并得到同样结果。请换一种做法，或直接说明结论；不要重复同样的调用。"
                        .to_string(),
                ));
            }
            None
        }
        LoopAction::Pause => Some(ToolSignal::Pause { signature }),
        LoopAction::Fail => Some(ToolSignal::Fail { signature }),
    }
}

/// 记录一次内部工具调用的审计开始行（running），返回记录 id。
async fn begin_internal_audit(
    spec: &RunSpec,
    call: &wc_llm::ToolCall,
    risk: &str,
) -> Option<String> {
    spec.store
        .begin_tool_call(ToolCallStart {
            call_id: call.id.clone(),
            session_id: spec.session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            tool_name: call.name.clone(),
            args_json: call.arguments.clone(),
            risk: risk.to_string(),
        })
        .await
        .ok()
}

/// `tool_call`：把调用分发回统一 `run_tool`，保证风险门、审批、证据与边界口径一致。
async fn handle_tool_call(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    record_id: Option<&str>,
) -> ToolSignal {
    let args: Value = match serde_json::from_str::<Value>(&call.arguments) {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            let text = "tool_call 参数错误：arguments 必须是 JSON 对象".to_string();
            return push_meta_tool_result(spec, messages, call, &text, false, record_id).await;
        }
        Err(error) => {
            let text = format!("tool_call 参数不是合法 JSON：{error}");
            return push_meta_tool_result(spec, messages, call, &text, false, record_id).await;
        }
    };
    let name = args.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty()
        || matches!(
            name,
            TOOL_LIST_TOOL | TOOL_SEARCH_TOOL | TOOL_CALL_TOOL | SKILL_TOOL | MEMORY_SEARCH_TOOL
        )
    {
        let text = format!("tool_call 参数错误：name 必须是真实工具名，不能为空或元工具（{name}）");
        return push_meta_tool_result(spec, messages, call, &text, false, record_id).await;
    }
    let inner_args = match args.get("arguments") {
        None | Some(Value::Null) => Value::Object(Default::default()),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(value) if value.is_object() => value,
            _ => {
                let message = format!(
                    "tool_call 参数错误：arguments 字符串不是合法 JSON 对象: {}",
                    truncate_text(text, 200)
                );
                return push_meta_tool_result(spec, messages, call, &message, false, record_id).await;
            }
        },
        Some(value) if value.is_object() => value.clone(),
        Some(_) => {
            let message = "tool_call 参数错误：arguments 必须是对象".to_string();
            return push_meta_tool_result(spec, messages, call, &message, false, record_id).await;
        }
    };
    let inner = wc_llm::ToolCall {
        id: call.id.clone(),
        name: name.to_string(),
        arguments: inner_args.to_string(),
    };
    // tool_call 自身审计行收尾（内部递归调用会另记一条真实工具审计）
    if let Some(record_id) = record_id {
        let _ = spec
            .store
            .finish_tool_call(record_id, "ok", Some(0), None, None)
            .await;
    }
    Box::pin(run_tool(spec, messages, &inner)).await
}

/// `skill`：按名称返回技能正文（提示资源，只作方法与风格参考；不进风险门）。
async fn handle_skill(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    record_id: Option<&str>,
) -> ToolSignal {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
    let name = args.get("name").and_then(Value::as_str).unwrap_or("");
    let (text, ok) = match spec
        .prompt_resources
        .iter()
        .find(|resource| resource.kind == "skill" && resource.name == name)
    {
        Some(resource) => (crate::prompt::render_skill_body(resource), true),
        None => {
            let names: Vec<&str> = spec
                .prompt_resources
                .iter()
                .filter(|resource| resource.kind == "skill")
                .map(|resource| resource.name.as_str())
                .collect();
            (
                format!("未知技能：{name}。可用技能：{}", names.join("、")),
                false,
            )
        }
    };
    push_meta_tool_result(spec, messages, call, &text, ok, record_id).await
}

/// `memory_search`：按需召回 L1/L2/L3 记忆，沿用预算、排序、审计记录与通道事件。
async fn handle_memory_search(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
    record_id: Option<&str>,
) -> ToolSignal {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .map(|message| message.content.clone())
                .unwrap_or_default()
        });
    let (text, ok) = match spec.memory.as_ref() {
        None => ("当前未启用记忆存储。".to_string(), false),
        Some(store) => {
            let today = wc_core::clock::local_day_string();
            match store.recall(&spec.root_session_id, &today).await {
                Ok(entries) if !entries.is_empty() => {
                    let candidates_count = entries.len();
                    let options = memory::RecallOptions {
                        half_life_days: spec.memory_recall_half_life_days,
                        min_score: spec.memory_recall_min_score,
                    };
                    let ordered = memory::rank_for_recall(entries, &query, &today, &options);
                    let (block, used) = memory::recall_block(&ordered, spec.memory_recall_tokens);
                    let injected_ids: Vec<String> = ordered
                        .iter()
                        .take(used)
                        .map(|entry| entry.id.clone())
                        .collect();
                    let block_tokens = crate::context::estimate_text_tokens(&block);
                    let record = memory::RecallRecord {
                        session_id: spec.root_session_id.clone(),
                        run_id: Some(spec.run_id.clone()),
                        query: query.clone(),
                        injected_ids,
                        candidates_count,
                        injected_count: used,
                        block_tokens,
                    };
                    if let Err(error) = store.record_recall(record).await {
                        tracing::warn!(%error, "记忆召回记录写入失败");
                    }
                    publish(
                        spec,
                        Channel::System,
                        "notice",
                        "memory_manager",
                        json!({
                            "code": "memory.recalled",
                            "text": format!("召回记忆 {used} 条"),
                            "level": "info",
                            "entries": used,
                            "candidates": candidates_count,
                            "tokens": block_tokens,
                        }),
                    );
                    if block.is_empty() {
                        ("没有符合预算的相关记忆。".to_string(), true)
                    } else {
                        (block, true)
                    }
                }
                Ok(_) => ("没有相关记忆。".to_string(), true),
                Err(error) => {
                    tracing::warn!(%error, "记忆召回失败");
                    (format!("记忆召回失败：{error}"), false)
                }
            }
        }
    };
    push_meta_tool_result(spec, messages, call, &text, ok, record_id).await
}

pub(super) async fn run_tool(
    spec: &RunSpec,
    messages: &mut Vec<ChatMessage>,
    call: &wc_llm::ToolCall,
) -> ToolSignal {
    let workdir_text = spec.workdir.to_string_lossy().to_string();

    // 统一前置管线 1：tools.disabled 对所有工具生效（含元工具/内部工具/ask_question）。
    if is_disabled(spec, &call.name) {
        let record_id = begin_internal_audit(spec, call, "low").await;
        let text = format!("工具 {} 已被禁用（tools.disabled），不允许调用", call.name);
        publish(
            spec,
            Channel::Execution,
            "tool.call",
            "execution_manager",
            json!({
                "tool_call_id": call.id,
                "tool_name": call.name,
                "args_digest": digest_args(&call.arguments),
                "risk": "low",
            }),
        );
        return finish_internal_tool(
            spec,
            messages,
            call,
            &text,
            false,
            InternalAudit {
                actor: "execution_manager",
                workdir_text: &workdir_text,
                record_id: record_id.as_deref(),
            },
        )
        .await;
    }

    // 元工具（只读目录/提示）：同样走审计与循环检测。
    if matches!(
        call.name.as_str(),
        TOOL_LIST_TOOL | TOOL_SEARCH_TOOL | TOOL_CALL_TOOL | SKILL_TOOL | MEMORY_SEARCH_TOOL
    ) {
        let record_id = begin_internal_audit(spec, call, "low").await;
        if call.name == TOOL_CALL_TOOL {
            return handle_tool_call(spec, messages, call, record_id.as_deref()).await;
        }
        if call.name == SKILL_TOOL {
            return handle_skill(spec, messages, call, record_id.as_deref()).await;
        }
        if call.name == MEMORY_SEARCH_TOOL {
            return handle_memory_search(spec, messages, call, record_id.as_deref()).await;
        }
        let (text, ok) = if call.name == TOOL_LIST_TOOL {
            tool_list_text(spec, &call.arguments)
        } else {
            tool_search_text(spec, &call.arguments)
        };
        return push_meta_tool_result(spec, messages, call, &text, ok, record_id.as_deref()).await;
    }

    // 子代理编排 / 任务白板内部工具：走同一审计、通道事件与循环检测管线。
    if let Some((output, ok, actor)) = invoke_internal_handler(spec, call).await {
        let record_id = begin_internal_audit(spec, call, "low").await;
        publish(
            spec,
            Channel::Execution,
            "tool.call",
            actor,
            json!({
                "tool_call_id": call.id,
                "tool_name": call.name,
                "args_digest": digest_args(&call.arguments),
                "risk": "low",
                "internal": true,
            }),
        );
        return finish_internal_tool(
            spec,
            messages,
            call,
            &output,
            ok,
            InternalAudit {
                actor,
                workdir_text: &workdir_text,
                record_id: record_id.as_deref(),
            },
        )
        .await;
    }

    // 生效风险档：逐工具策略覆盖（tools.policies[*].risk）优先于工具自声明风险档。
    let raw_risk = spec.tools.risk_of(&call.name).unwrap_or(RiskLevel::Medium);
    let risk = spec
        .gate
        .as_ref()
        .and_then(|gate| gate.config().tool_policies.get(&call.name))
        .and_then(|policy| policy.risk)
        .unwrap_or(raw_risk);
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
    // 审计开始行：工具执行前即落 running（挂死/崩溃也留在库里有记录）。
    let record_id = spec
        .store
        .begin_tool_call(ToolCallStart {
            call_id: call.id.clone(),
            session_id: spec.session_id.clone(),
            run_id: Some(spec.run_id.clone()),
            tool_name: call.name.clone(),
            args_json: call.arguments.clone(),
            risk: risk.as_str().to_string(),
        })
        .await
        .ok();

    let parsed: Result<Value, _> = if call.arguments.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&call.arguments)
    };
    let outcome = match parsed {
        Err(error) => ToolOutcome::failed(
            ErrorCode::ToolArgs,
            format!(
                "工具参数不是合法 JSON（{error}）: {}",
                truncate_text(&call.arguments, 200)
            ),
        ),
        Ok(args) if call.name == ASK_QUESTION_TOOL => ask_user(spec, call, &args).await,
        Ok(args) if !args.is_object() => ToolOutcome::failed(
            ErrorCode::ToolArgs,
            format!("工具参数错误（{}）：参数必须是 JSON 对象", call.name),
        ),
        Ok(args) => match spec.tools.validate_args(&call.name, &args) {
            Err(message) => ToolOutcome::failed(
                ErrorCode::ToolArgs,
                format!("工具参数错误（{}）：{message}", call.name),
            ),
            Ok(()) => {
                let mut approved = false;
                match gate_check(spec, call, risk, &args, &workdir_text, &mut approved).await {
                    Some(denied) => denied,
                    None => {
                        let ctx = ToolContext::new(&spec.workdir)
                            .with_output_dir(spec.output_dir.clone())
                            .with_timeout(spec.tool_timeout)
                            .with_cancel(spec.cancel.clone())
                            .with_env_opt(spec.env.clone());
                        // 外层硬超时 + 取消兜底：无论工具是否自觉检查 ctx.timeout/cancel，
                        // 都保证在 tool_timeout / 取消后返回一条结果（不给并行批次留孤儿）。
                        tokio::select! {
                            _ = spec.cancel.cancelled() => ToolOutcome::cancelled(),
                            timed = tokio::time::timeout(
                                spec.tool_timeout,
                                spec.tools.call_authorized(&call.name, &ctx, args, Some(risk), approved),
                            ) => match timed {
                                Ok(outcome) => outcome,
                                Err(_) => ToolOutcome::timeout(format!(
                                    "工具 {} 执行超时（{}s）",
                                    call.name,
                                    spec.tool_timeout.as_secs()
                                )),
                            },
                        }
                    }
                }
            }
        },
    };

    if let Some(record_id) = &record_id
        && let Err(error) = spec
            .store
            .finish_tool_call(
                record_id,
                outcome.status.as_str(),
                Some(outcome.duration_ms as i64),
                None,
                None,
            )
            .await
    {
        tracing::warn!(%error, "工具调用审计收尾失败");
    }

    // 执行错误 / 文档摘要属过程流水，发通道事件。
    if outcome.status != ToolStatus::Ok {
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
        let digest = crate::digest::maybe_digest(
            Some(&roles),
            &spec.digest,
            &outcome.output,
            spec.digest_input_chars,
        )
        .await;
        if digest.used_digest {
            tool_text = digest.text.clone();
            for stats in &digest.stats {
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

    // 工具原始输出落证据库：写库前先脱敏；关联通过证据关联表精确挂到本次工具调用。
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
                node_key: None,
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
                if let Some(record_id) = &record_id {
                    let _ = spec.store.attach_tool_evidence(record_id, &saved.id).await;
                }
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

    // 超过内联上限：提示放在边界结束标记之前（保持边界包裹完整；内容本身已截断）。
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
        if spec.boundary_wrap
            && let Some(pos) = tool_text.rfind("<<<END_UNTRUSTED_TOOL_OUTPUT")
        {
            tool_text.insert_str(pos, &format!("{hint}\n"));
        } else {
            tool_text.push_str(&hint);
        }
    }

    let content = MessageContent::tool_result_named(&call.id, &call.name, &tool_text);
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
    observe_loop(spec, call, &outcome.output, &workdir_text).unwrap_or(ToolSignal::Continue)
}

/// 执行子代理/任务白板内部工具，返回 `(输出, 是否成功, actor)`；不是内部工具返回 `None`。
async fn invoke_internal_handler(
    spec: &RunSpec,
    call: &wc_llm::ToolCall,
) -> Option<(String, bool, &'static str)> {
    if spec.subagent_tools && crate::subagents::SUBAGENT_TOOLS.contains(&call.name.as_str()) {
        let (output, ok) = match spec.subagent_handler.clone() {
            Some(handler) => {
                if call.name == crate::subagents::SPAWN_SUBAGENT_TOOL && !spec.spawn_subagent_allowed
                {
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
        return Some((output, ok, "subagent_manager"));
    }
    if spec.board_tools
        && matches!(
            call.name.as_str(),
            crate::board::BOARD_LIST_TOOL
                | crate::board::BOARD_CREATE_TOOL
                | crate::board::BOARD_UPDATE_TOOL
                | crate::board::BOARD_FINDING_TOOL
        )
    {
        let (output, ok) = board_tool_output(spec, call).await;
        return Some((output, ok, "board"));
    }
    None
}

async fn board_tool_output(spec: &RunSpec, call: &wc_llm::ToolCall) -> (String, bool) {
    let args: Value = if call.arguments.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(&call.arguments) {
            Ok(value) if value.is_object() => value,
            _ => return ("任务白板工具参数不是合法 JSON 对象".to_string(), false),
        }
    };
    match call.name.as_str() {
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
                        .map(|item| {
                            json!({"kind": item.kind, "content": item.content, "task_id": item.task_id})
                        })
                        .collect();
                    let facts: Vec<Value> = spec
                        .store
                        .board_list_facts(&spec.root_session_id)
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .take(30)
                        .map(|fact| {
                            json!({
                                "id": fact.id,
                                "kind": fact.kind,
                                "node_key": fact.node_key,
                                "content": truncate_text(&fact.content, 240),
                                "asset_ids": fact.asset_ids,
                                "evidence_ids": fact.evidence_ids,
                            })
                        })
                        .collect();
                    (
                        serde_json::to_string_pretty(
                            &json!({"tasks": tasks, "findings": findings, "facts": facts}),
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
                && !matches!(status, "in_progress" | "failed")
            {
                return (
                    format!(
                        "status 只能是 in_progress / failed（done 由系统按节点执行终态写入），收到: {status}"
                    ),
                    false,
                );
            }
            let resolved = match spec.store.board_list_tasks(&spec.root_session_id).await {
                Ok(tasks) => tasks.into_iter().find(|task| {
                    task.id == raw_id || task.plan_node_key.as_deref() == Some(raw_id.as_str())
                }),
                Err(_) => None,
            };
            let Some(task) = resolved else {
                return (format!("未找到任务: {raw_id}"), false);
            };
            let result_summary = args
                .get("result_summary")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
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
        crate::board::BOARD_FINDING_TOOL => {
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if content.is_empty() {
                return ("缺少 content".to_string(), false);
            }
            let requested_evidence: Vec<String> = args
                .get("evidence_ids")
                .or_else(|| args.get("evidence_id"))
                .map(|value| match value {
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|id| id.trim().to_string())
                        .filter(|id| !id.is_empty())
                        .collect(),
                    Value::String(text) => {
                        vec![text.trim().to_string()]
                            .into_iter()
                            .filter(|id| !id.is_empty())
                            .collect()
                    }
                    _ => Vec::new(),
                })
                .unwrap_or_default();
            // 显式证据先做强校验（存在且属于本会话树），非法直接拒绝且不创建 finding。
            if !requested_evidence.is_empty()
                && let Some(env) = spec.env.clone()
                && let Err(error) = env
                    .invoke(
                        "evidence_check",
                        json!({"evidence_ids": requested_evidence}),
                    )
                    .await
            {
                return (format!("共享情报失败: {error}"), false);
            }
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
                Ok(Some(finding)) => {
                    let mut evidence_ids = requested_evidence.clone();
                    if let Some(env) = spec.env.clone() {
                        match env
                            .invoke(
                                "finding_created",
                                json!({
                                    "finding_id": finding.id,
                                    "run_id": spec.run_id,
                                    "evidence_ids": requested_evidence,
                                }),
                            )
                            .await
                        {
                            Ok(value) => {
                                if let Some(items) =
                                    value.get("evidence_ids").and_then(Value::as_array)
                                {
                                    evidence_ids = items
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string)
                                        .collect();
                                }
                            }
                            Err(error) => {
                                return (
                                    format!("共享情报 {} 已创建但关联证据失败: {error}", finding.id),
                                    false,
                                );
                            }
                        }
                        let node_key = args
                            .get("node_key")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        if let Err(error) = env
                            .invoke(
                                "fact_record",
                                json!({
                                    "content": finding.content,
                                    "kind": "finding",
                                    "fact_type": finding.kind,
                                    "node_key": node_key,
                                    "asset_ids": [],
                                    "evidence_ids": evidence_ids,
                                    "source": "board",
                                    "run_id": spec.run_id,
                                }),
                            )
                            .await
                        {
                            tracing::warn!(%error, "白板情报写入探索事实失败");
                        }
                    }
                    let linked = if evidence_ids.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "；已关联证据 {} 条（{}）",
                            evidence_ids.len(),
                            evidence_ids.join(", ")
                        )
                    };
                    (
                        format!(
                            "已共享情报 {}（{}）：{}{linked}",
                            finding.id,
                            finding.kind,
                            truncate_text(&finding.content, 120)
                        ),
                        true,
                    )
                }
                Ok(None) => ("任务白板未启用".to_string(), false),
                Err(error) => (format!("共享情报失败: {error}"), false),
            }
        }
        _ => ("未知白板工具".to_string(), false),
    }
}

/// `ask_question`：发 `execution.question.asked` 并挂起等人工回答（有超时与取消兜底）。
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
        Some(handler) => {
            let ask = handler.ask(request);
            tokio::select! {
                _ = spec.cancel.cancelled() => {
                    publish(
                        spec,
                        Channel::Execution,
                        "question.answered",
                        "run_manager",
                        json!({
                            "question_id": question_id,
                            "tool_call_id": call.id,
                            "status": "cancelled",
                        }),
                    );
                    return ToolOutcome::cancelled();
                }
                result = tokio::time::timeout(spec.question_timeout, ask) => result.unwrap_or(None),
            }
        }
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
