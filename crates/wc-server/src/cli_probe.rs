//! CLI-tool 自动探测：运行 `--help` / `-h` 并解析帮助输出，生成参数 schema 与参数模板。
//!
//! 兼容性与健壮性要点：
//! - 有些工具输出帮助后不会退出（例如等待 stdin / 自带运行时）：读到输出后空闲 350ms 即回收进程，
//!   避免超时把已打印的帮助丢掉；
//! - 支持 clap 风格（`-w, --wordlist <WORDLIST>` + 下一行说明）、Go flag 风格（`-d string` + 下一行说明）；
//! - 支持子命令型工具（`Commands:` / `Available Commands:` / `Subcommands:`）：并发探测子命令帮助，
//!   按 subcommand 生成独立参数模板与 schema（默认选参数最多的子命令），并返回全部可探测子命令供前端切换；
//! - 参数模板用 `{{参数名}}` 占位符：Usage 里必需的 flag / 位置参数进模板，其余可选参数进 schema。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;

/// 单次帮助抓取的硬超时。
const HELP_TIMEOUT: Duration = Duration::from_millis(2500);
/// 已有输出后的空闲回收时间（输出后挂起的工具快速返回）。
const IDLE_AFTER_OUTPUT: Duration = Duration::from_millis(350);
/// 并发探测的子命令上限。
const MAX_SUBCOMMAND_PROBES: usize = 10;

/// 对一条命令做探测（`extra_args` 会放在 `--help` 前面）。
pub async fn probe(command: &str, extra_args: &[String]) -> Result<Value, String> {
    let command = command.trim();
    if command.is_empty() {
        return Err("command 不能为空".to_string());
    }

    // 指定了额外参数（如子命令）：直接探测 `command <args...> --help`，返回该子命令的参数模板与 schema。
    if !extra_args.is_empty() {
        let mut args = extra_args.to_vec();
        args.push("--help".to_string());
        let (text, _) = capture_help(command, &args).await?;
        let mut clean = strip_ansi(&text);
        if clean.trim().is_empty() {
            let mut args_h = extra_args.to_vec();
            args_h.push("-h".to_string());
            if let Ok((text_h, _)) = capture_help(command, &args_h).await {
                clean = strip_ansi(&text_h);
            }
        }
        if clean.trim().is_empty() {
            return Err(format!(
                "子命令 {} 没有输出帮助信息（--help / -h 均为空）",
                extra_args.join(" ")
            ));
        }
        let parsed = parse_help(&clean, Some(&extra_args[0]));
        let args_template = parsed.template.trim().to_string();
        let template_tokens: Vec<String> = args_template
            .split_whitespace()
            .map(str::to_string)
            .collect();
        return Ok(json!({
            "name": suggest_cli_name(command),
            "command": command,
            "args": template_tokens,
            "args_template": args_template,
            "description": parsed.description,
            "params": parsed.params,
            "risk": suggest_cli_risk(command),
            "flags": parsed.flags.iter().map(|flag| json!({
                "key": flag.key,
                "takes_value": flag.takes_value,
                "type": flag.kind,
                "description": flag.description,
            })).collect::<Vec<_>>(),
            "subcommands": [],
            "available_subcommands": [],
            "subcommands_total": 0,
            "default_subcommand": extra_args[0],
            "help_preview": preview(&clean),
        }));
    }

    let mut root_args: Vec<String> = extra_args.to_vec();
    root_args.push("--help".to_string());
    let (mut root_text, _) = capture_help(command, &root_args).await?;
    let mut root_clean = strip_ansi(&root_text);
    if root_clean.trim().is_empty() {
        let mut h_args: Vec<String> = extra_args.to_vec();
        h_args.push("-h".to_string());
        if let Ok((text, _)) = capture_help(command, &h_args).await {
            root_text = text;
            root_clean = strip_ansi(&root_text);
        }
    }
    if root_clean.trim().is_empty() {
        return Err("命令没有输出帮助信息（--help / -h 均为空）".to_string());
    }
    let root = parse_help(&root_clean, None);

    // 子命令型工具：并发探测各子命令帮助（clap 根帮助常常只有 -h/--help，参数全在子命令里）
    let mut probed: Vec<ProbedSubcommand> = Vec::new();
    if !root.subcommands.is_empty() {
        let mut handles = Vec::new();
        for sub in root.subcommands.iter().take(MAX_SUBCOMMAND_PROBES).cloned() {
            let command = command.to_string();
            let extra = extra_args.to_vec();
            let sub_name = sub.name.clone();
            let sub_name_h = sub_name.clone();
            handles.push((
                sub,
                tokio::spawn(async move {
                    let mut args = extra.clone();
                    args.push(sub_name.clone());
                    args.push("--help".to_string());
                    let mut text = capture_help(&command, &args)
                        .await
                        .map(|(text, _)| text)
                        .unwrap_or_default();
                    if strip_ansi(&text).trim().is_empty() {
                        let mut args_h = extra;
                        args_h.push(sub_name_h);
                        args_h.push("-h".to_string());
                        if let Ok((text_h, _)) = capture_help(&command, &args_h).await {
                            text = text_h;
                        }
                    }
                    strip_ansi(&text)
                }),
            ));
        }
        for (info, handle) in handles {
            let text = handle.await.unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            let parsed = parse_help(&text, Some(&info.name));
            probed.push(ProbedSubcommand { info, text, parsed });
        }
    }

    let default_sub = probed
        .iter()
        .enumerate()
        .filter(|(_, sub)| !sub.parsed.flags.is_empty())
        .max_by_key(|(_, sub)| sub.parsed.flags.len())
        .map(|(index, _)| index);

    let (params, args_template, description, help_preview, flags) = if let Some(index) = default_sub
    {
        let chosen = &probed[index];
        (
            chosen.parsed.params.clone(),
            chosen.parsed.template.clone(),
            if chosen.parsed.description.is_empty() {
                root.description.clone()
            } else {
                chosen.parsed.description.clone()
            },
            preview(&chosen.text),
            chosen.parsed.flags.clone(),
        )
    } else {
        (
            root.params.clone(),
            root.template.clone(),
            root.description.clone(),
            preview(&root_clean),
            root.flags.clone(),
        )
    };

    let subcommands: Vec<Value> = probed
        .iter()
        .map(|sub| {
            json!({
                "name": sub.info.name,
                "description": if sub.parsed.description.is_empty() { sub.info.description.clone() } else { sub.parsed.description.clone() },
                "args_template": sub.parsed.template,
                "params": sub.parsed.params,
                "flag_count": sub.parsed.flags.len(),
                "help_preview": preview(&sub.text),
            })
        })
        .collect();

    let default_subcommand = default_sub
        .and_then(|index| probed.get(index))
        .map(|sub| sub.info.name.clone())
        .or_else(|| probed.first().map(|sub| sub.info.name.clone()));

    let args_template = args_template.trim().to_string();
    let template_tokens: Vec<String> = args_template
        .split_whitespace()
        .map(str::to_string)
        .collect();

    Ok(json!({
        "name": suggest_cli_name(command),
        "command": command,
        "args": template_tokens,
        "args_template": args_template,
        "description": description,
        "params": params,
        "risk": suggest_cli_risk(command),
        "flags": flags
            .iter()
            .map(|flag| json!({
                "key": flag.key,
                "takes_value": flag.takes_value,
                "type": flag.kind,
                "description": flag.description,
            }))
            .collect::<Vec<_>>(),
        "subcommands": subcommands,
        "available_subcommands": root
            .subcommands
            .iter()
            .map(|sub| json!({"name": sub.name, "description": sub.description}))
            .collect::<Vec<_>>(),
        "subcommands_total": root.subcommands.len(),
        "default_subcommand": default_subcommand,
        "help_preview": help_preview,
    }))
}

struct ProbedSubcommand {
    info: Subcommand,
    text: String,
    parsed: ParsedHelp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedFlag {
    key: String,
    long: Option<String>,
    short: Option<String>,
    takes_value: bool,
    /// JSON schema 类型：`string` / `integer` / `number` / `boolean`
    kind: &'static str,
    description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Subcommand {
    name: String,
    description: String,
}

#[derive(Debug, Clone)]
struct ParsedHelp {
    flags: Vec<ParsedFlag>,
    description: String,
    subcommands: Vec<Subcommand>,
    params: Value,
    template: String,
}

/// 抓取帮助输出：子进程 stdout+stderr 增量收集；输出后挂起的进程在空闲 350ms 后回收，
/// 返回已捕获的文本（避免超时丢输出）；进程不存在时返回 Err。
async fn capture_help(command: &str, args: &[String]) -> Result<(String, bool), String> {
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|error| format!("无法执行 {command}: {error}"))?;
    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, stdout_buf.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, stderr_buf.clone());
    }
    let started = Instant::now();
    let mut last_len = 0usize;
    let mut last_change = Instant::now();
    let mut killed = false;
    loop {
        let exited = child.try_wait().ok().flatten().is_some();
        let len = stdout_buf.lock().map(|buf| buf.len()).unwrap_or(0)
            + stderr_buf.lock().map(|buf| buf.len()).unwrap_or(0);
        if len != last_len {
            last_len = len;
            last_change = Instant::now();
        }
        if exited {
            break;
        }
        if len > 0 && last_change.elapsed() >= IDLE_AFTER_OUTPUT {
            killed = true;
            let _ = tokio::time::timeout(Duration::from_millis(500), child.kill()).await;
            break;
        }
        if started.elapsed() >= HELP_TIMEOUT {
            killed = true;
            let _ = tokio::time::timeout(Duration::from_millis(500), child.kill()).await;
            break;
        }
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
    if !killed {
        // 正常退出：给 reader 一点时间把剩余数据读完
        tokio::time::sleep(Duration::from_millis(40)).await;
    } else {
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    let stdout = stdout_buf
        .lock()
        .map(|buf| String::from_utf8_lossy(&buf).to_string())
        .unwrap_or_default();
    let stderr = stderr_buf
        .lock()
        .map(|buf| String::from_utf8_lossy(&buf).to_string())
        .unwrap_or_default();
    Ok((format!("{stdout}{stderr}"), killed))
}

fn spawn_reader<R: AsyncReadExt + Unpin + Send + 'static>(mut reader: R, buf: Arc<Mutex<Vec<u8>>>) {
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf.lock() {
                        guard.extend_from_slice(&chunk[..n]);
                    }
                }
            }
        }
    });
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') || chars.peek() == Some(&'(') {
                let kind = chars.next();
                if kind == Some('(') {
                    chars.next();
                } else {
                    while let Some(&next) = chars.peek() {
                        chars.next();
                        if next.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn preview(text: &str) -> String {
    text.chars().take(2000).collect()
}

/// 清洗成 JSON 属性 key（小写、字母数字下划线）。
fn sanitize_key(text: &str) -> String {
    let mut key = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            key.push(ch.to_ascii_lowercase());
        } else if !key.ends_with('_') && !key.is_empty() {
            key.push('_');
        }
    }
    let key = key.trim_matches('_').to_string();
    if key.is_empty() {
        "arg".to_string()
    } else if key.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        format!("arg_{key}")
    } else {
        key
    }
}

fn is_metavar_token(token: &str) -> bool {
    let trimmed = token.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && (trimmed.starts_with('<')
            || trimmed.starts_with('[')
            || (trimmed
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
                && trimmed.len() >= 2))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Other,
    Flags,
    Commands,
    Arguments,
}

fn header_section(trimmed: &str) -> Option<Section> {
    let lower = trimmed.trim_end_matches(':').trim().to_ascii_lowercase();
    match lower.as_str() {
        "options" | "flags" | "optional flags" | "global options" | "global flags" => {
            Some(Section::Flags)
        }
        "commands" | "available commands" | "subcommands" => Some(Section::Commands),
        "arguments" | "args" | "positional arguments" => Some(Section::Arguments),
        _ => None,
    }
}

fn parse_help(text: &str, subcommand: Option<&str>) -> ParsedHelp {
    let mut flags: Vec<ParsedFlag> = Vec::new();
    let mut pending: Option<ParsedFlag> = None;
    let mut subcommands: Vec<Subcommand> = Vec::new();
    let mut required_positionals: Vec<String> = Vec::new();
    let mut optional_positionals: Vec<String> = Vec::new();
    let mut usage: Option<String> = None;
    let mut section = Section::Other;
    let mut seen_usage = false;
    let mut description_candidates: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        let indent = line.len() - line.trim_start().len();

        // Usage 行（可能在任意位置，但通常靠前）
        let lower_trimmed = trimmed.to_ascii_lowercase();
        if lower_trimmed.starts_with("usage:") || lower_trimmed.starts_with("用法:") {
            let rest = trimmed
                .split_once([':', '：'])
                .map(|(_, value)| value.trim().to_string())
                .unwrap_or_default();
            usage = Some(rest);
            seen_usage = true;
            if let Some(flag) = pending.take() {
                flags.push(flag);
            }
            section = Section::Flags;
            continue;
        }
        if trimmed.is_empty() {
            if let Some(flag) = pending.take() {
                flags.push(flag);
            }
            continue;
        }
        if let Some(next_section) = header_section(trimmed) {
            if let Some(flag) = pending.take() {
                flags.push(flag);
            }
            section = next_section;
            continue;
        }
        if !seen_usage && trimmed.chars().count() >= 8 && trimmed.chars().count() <= 180 {
            let letters = trimmed.chars().filter(|ch| ch.is_alphabetic()).count();
            let ratio = letters as f32 / trimmed.chars().count().max(1) as f32;
            if ratio >= 0.62 && !trimmed.starts_with("http") {
                description_candidates.push(trimmed.to_string());
            }
        }

        match section {
            Section::Commands => {
                if indent == 0 {
                    continue;
                }
                let mut parts = trimmed.splitn(2, char::is_whitespace);
                let name = parts.next().unwrap_or("").trim();
                let rest = parts.next().unwrap_or("").trim();
                if name.is_empty()
                    || name.starts_with('-')
                    || name == "help"
                    || !name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
                {
                    continue;
                }
                if !subcommands.iter().any(|sub| sub.name == name) {
                    subcommands.push(Subcommand {
                        name: name.to_string(),
                        description: rest.chars().take(160).collect(),
                    });
                }
            }
            Section::Arguments => {
                if let Some(flag) = pending.take() {
                    flags.push(flag);
                }
                if indent == 0 {
                    continue;
                }
                if trimmed.starts_with('<')
                    && let Some(end) = trimmed.find('>')
                    && end > 1
                {
                    required_positionals.push(trimmed[1..end].to_string());
                } else if trimmed.starts_with('[')
                    && let Some(end) = trimmed.find(']')
                    && end > 1
                {
                    let inner = trimmed[1..end].trim();
                    // 只收集像位置参数名的项（跳过 [OPTIONS]/[flags] 等占位段）
                    if !inner.is_empty()
                        && !inner
                            .chars()
                            .all(|ch| ch.is_ascii_uppercase() || ch == '_')
                        && !inner.eq_ignore_ascii_case("options")
                    {
                        optional_positionals.push(inner.to_string());
                    }
                }
            }
            Section::Flags => {
                if trimmed.starts_with('-') {
                    if let Some(flag) = pending.take() {
                        flags.push(flag);
                    }
                    let (flags_part, inline_desc) = split_flag_and_desc(trimmed);
                    if let Some(mut parsed) = parse_flag_spec(&flags_part) {
                        parsed.description = inline_desc;
                        if !parsed.description.is_empty() {
                            flags.push(parsed);
                        } else {
                            pending = Some(parsed);
                        }
                    }
                } else if let Some(flag) = pending.as_mut() {
                    // 续行描述（clap 两行式 / Go flag 下一行说明）
                    if !flag.description.is_empty() {
                        flag.description.push(' ');
                    }
                    flag.description.push_str(trimmed);
                }
            }
            Section::Other => {}
        }
    }
    if let Some(flag) = pending.take() {
        flags.push(flag);
    }
    // 去重（同 key 保留第一条）
    let mut dedup: Vec<ParsedFlag> = Vec::new();
    for flag in flags {
        if !dedup.iter().any(|existing| existing.key == flag.key) {
            dedup.push(flag);
        }
    }
    let flags = dedup;

    let description = description_candidates
        .iter()
        .max_by_key(|line| line.chars().filter(|ch| ch.is_alphabetic()).count())
        .cloned()
        .unwrap_or_default();

    let usage_ref = usage.as_deref().unwrap_or("");
    let (params, template_tokens) = build_schema_and_template(
        usage_ref,
        subcommand,
        &flags,
        &required_positionals,
        &optional_positionals,
    );
    let template = template_tokens.join(" ");

    ParsedHelp {
        flags,
        description,
        subcommands,
        params,
        template,
    }
}

/// 把一行拆成「flag 定义部分」与「行内说明」：以 2+ 连续空白（或 tab）分隔。
fn split_flag_and_desc(trimmed: &str) -> (String, String) {
    let chars: Vec<(usize, char)> = trimmed.char_indices().collect();
    for pair in chars.windows(2) {
        let (idx, ch) = pair[0];
        let (_, next) = pair[1];
        if (ch == ' ' || ch == '\t') && (next == ' ' || next == '\t') {
            let flags_part = trimmed[..idx].trim().to_string();
            let desc = trimmed[idx..].trim().to_string();
            return (flags_part, desc);
        }
    }
    (trimmed.trim().to_string(), String::new())
}

/// 解析 flag 定义部分（如 `-w, --wordlist <WORDLIST>` 或 Go 风格 `-d string` / `-active`）。
/// help/version 类 flag 被忽略（返回 None）。
fn parse_flag_spec(flags_part: &str) -> Option<ParsedFlag> {
    let tokens: Vec<&str> = flags_part
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    let mut long: Option<String> = None;
    let mut short: Option<String> = None;
    let mut takes_value = false;
    let mut kind = "boolean";
    let mut metavar: Option<String> = None;

    for token in &tokens {
        if token.starts_with('-') {
            let cleaned = token
                .trim_start_matches('-')
                .trim_end_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
                .to_string();
            if cleaned.is_empty() {
                continue;
            }
            if token.starts_with("--") || cleaned.len() > 1 {
                if long.is_none() {
                    long = Some(cleaned);
                }
            } else if short.is_none() {
                short = Some(cleaned);
            }
            continue;
        }
        // 非 - 开头的 token：可能是 <METAVAR> 或 Go flag 类型
        if token.starts_with('<') || token.starts_with('[') {
            let inner = token
                .trim_matches(|ch| ch == '<' || ch == '>' || ch == '[' || ch == ']')
                .trim_start_matches('=');
            if !inner.is_empty() {
                takes_value = true;
                kind = "string";
                metavar = Some(inner.to_string());
            }
            continue;
        }
        match token.to_ascii_lowercase().as_str() {
            "string" | "str" | "value" | "path" | "file" | "duration" | "[]string" => {
                takes_value = true;
                kind = "string";
            }
            "int" | "int8" | "int16" | "int32" | "int64" | "uint" | "uint8" | "uint16"
            | "uint32" | "uint64" => {
                takes_value = true;
                kind = "integer";
            }
            "float" | "float32" | "float64" => {
                takes_value = true;
                kind = "number";
            }
            "bool" | "boolean" => {
                takes_value = false;
                kind = "boolean";
            }
            other => {
                // 例如 `--pattern <PATTERN>` 或 `--pattern=PATTERN`
                if let Some(rest) = other.strip_prefix('<') {
                    takes_value = true;
                    kind = "string";
                    metavar = Some(rest.trim_end_matches('>').to_string());
                }
            }
        }
    }
    let key = long.clone().or_else(|| short.clone())?;
    let lower_key = key.to_ascii_lowercase();
    if matches!(lower_key.as_str(), "help" | "version")
        || matches!(short.as_deref(), Some("h") | Some("V"))
    {
        return None;
    }
    if metavar.is_some() {
        takes_value = true;
    }
    Some(ParsedFlag {
        key,
        long,
        short,
        takes_value,
        kind,
        description: String::new(),
    })
}

#[derive(Debug, Clone)]
struct Requirement {
    flag: Option<String>,
    metavar: Option<String>,
    positional: bool,
}

/// 解析 Usage 行中的必需项（跳过 `[OPTIONS]` / `[flags]` 这类可选段）。
fn parse_usage_requirements(usage: &str, subcommand: Option<&str>) -> Vec<Requirement> {
    let tokens: Vec<&str> = usage.split_whitespace().collect();
    if tokens.is_empty() {
        return Vec::new();
    }
    // 去掉可选段（方括号内的内容）
    let mut kept: Vec<String> = Vec::new();
    let mut depth = 0usize;
    for token in tokens {
        let mut piece = String::new();
        for ch in token.chars() {
            match ch {
                '[' => depth += 1,
                ']' => depth = depth.saturating_sub(1),
                _ if depth == 0 => piece.push(ch),
                _ => {}
            }
        }
        if !piece.is_empty() {
            kept.push(piece);
        }
    }
    // 跳过程序名（以及子命令名本身）
    let mut start = 0usize;
    if !kept.is_empty() {
        start = 1;
    }
    if let Some(sub) = subcommand {
        for (index, token) in kept.iter().enumerate().skip(1) {
            let base = token.to_ascii_lowercase();
            let sub_lower = sub.to_ascii_lowercase();
            if base == sub_lower || base.ends_with(&sub_lower) {
                start = index + 1;
                break;
            }
        }
    }
    let rest = &kept[start.min(kept.len())..];
    let mut requirements = Vec::new();
    let mut index = 0usize;
    while index < rest.len() {
        let token = rest[index].as_str();
        if token.starts_with('-') && token.len() > 1 {
            let mut flag = token.to_string();
            let mut metavar: Option<String> = None;
            if let Some((before, after)) = token.split_once('=') {
                flag = before.to_string();
                metavar = Some(after.trim_matches(|ch| ch == '<' || ch == '>').to_string());
            } else if let Some(next) = rest.get(index + 1)
                && is_metavar_token(next)
            {
                metavar = Some(
                    next.trim_matches(|ch| ch == '<' || ch == '>' || ch == '[' || ch == ']')
                        .to_string(),
                );
                index += 1;
            }
            requirements.push(Requirement {
                flag: Some(flag),
                metavar,
                positional: false,
            });
        } else if token.starts_with('<') && token.ends_with('>') {
            requirements.push(Requirement {
                flag: None,
                metavar: Some(token.trim_matches(|ch| ch == '<' || ch == '>').to_string()),
                positional: true,
            });
        } else if token
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
            && token.len() >= 2
        {
            requirements.push(Requirement {
                flag: None,
                metavar: Some(token.to_string()),
                positional: true,
            });
        }
        index += 1;
    }
    requirements
}

fn flag_matches(flag: &ParsedFlag, flag_token: &str) -> bool {
    let cleaned = flag_token.trim_start_matches('-');
    if flag_token.starts_with("--") {
        flag.long.as_deref() == Some(cleaned)
    } else if cleaned.len() == 1 {
        flag.short.as_deref() == Some(cleaned) || flag.long.as_deref() == Some(cleaned)
    } else {
        flag.long.as_deref() == Some(cleaned) || flag.key == cleaned
    }
}

/// 按 Usage 必需项 + 全部 flag 生成参数 schema 与参数模板 tokens。
fn build_schema_and_template(
    usage: &str,
    subcommand: Option<&str>,
    flags: &[ParsedFlag],
    required_positionals: &[String],
    optional_positionals: &[String],
) -> (Value, Vec<String>) {
    let mut properties: BTreeMap<String, Value> = BTreeMap::new();
    let mut required: Vec<String> = Vec::new();
    let mut template: Vec<String> = Vec::new();
    let mut consumed_flags: Vec<String> = Vec::new();
    if let Some(sub) = subcommand {
        template.push(sub.to_string());
    }

    let mut requirements = parse_usage_requirements(usage, subcommand);
    // 补上 Arguments 段里声明但 Usage 行没写出来的必需位置参数
    for name in required_positionals {
        let sanitized = sanitize_key(name);
        if !requirements.iter().any(|req| {
            req.positional
                && req.metavar.as_deref().map(sanitize_key).as_deref() == Some(sanitized.as_str())
        }) {
            requirements.push(Requirement {
                flag: None,
                metavar: Some(name.clone()),
                positional: true,
            });
        }
    }

    for requirement in requirements {
        if let Some(flag_token) = requirement.flag {
            let matched = flags
                .iter()
                .find(|flag| flag_matches(flag, &flag_token))
                .cloned();
            let placeholder = requirement
                .metavar
                .as_deref()
                .map(sanitize_key)
                .unwrap_or_else(|| {
                    matched
                        .as_ref()
                        .map(|flag| sanitize_key(&flag.key))
                        .unwrap_or_else(|| sanitize_key(flag_token.trim_start_matches('-')))
                });
            let is_boolean_flag = matched
                .as_ref()
                .is_some_and(|flag| !flag.takes_value);
            if is_boolean_flag {
                if let Some(flag) = &matched {
                    consumed_flags.push(flag.key.clone());
                    let mut desc = flag.description.trim().to_string();
                    if desc.is_empty() {
                        desc = format!("布尔开关（{}）", flag_token);
                    }
                }
                properties.insert(
                    placeholder.clone(),
                    json!({
                        "type": "boolean",
                        "description": format!("布尔开关（{}），true 时追加该 flag", flag_token),
                    }),
                );
                // 布尔 flag 不需要值占位符，模板只带 flag 本身
                template.push(flag_token);
                continue;
            }
            let (kind, description) = match &matched {
                Some(flag) => {
                    consumed_flags.push(flag.key.clone());
                    let mut desc = flag.description.trim().to_string();
                    if desc.is_empty() {
                        desc = format!("必填参数（{}）", flag_token);
                    } else {
                        desc.push_str(&format!("（必填，参数 {}）", flag_token));
                    }
                    (flag.kind, desc)
                }
                None => ("string", format!("必填参数（{}）", flag_token)),
            };
            properties.insert(
                placeholder.clone(),
                json!({ "type": kind, "description": description }),
            );
            if !required.contains(&placeholder) {
                required.push(placeholder.clone());
            }
            template.push(flag_token);
            template.push(format!("{{{{{placeholder}}}}}"));
        } else if let Some(metavar) = requirement.metavar {
            let placeholder = sanitize_key(&metavar);
            properties.entry(placeholder.clone()).or_insert_with(|| {
                json!({
                    "type": "string",
                    "description": format!("位置参数 <{metavar}>（必填）")
                })
            });
            if !required.contains(&placeholder) {
                required.push(placeholder.clone());
            }
            template.push(format!("{{{{{placeholder}}}}}"));
        }
    }

    for name in optional_positionals {
        let placeholder = sanitize_key(name);
        if properties.contains_key(&placeholder) {
            continue;
        }
        properties.insert(
            placeholder,
            json!({
                "type": "string",
                "description": format!("位置参数 {name}（可选）")
            }),
        );
    }

    for flag in flags {
        if consumed_flags.iter().any(|key| key == &flag.key) {
            continue;
        }
        let key = sanitize_key(&flag.key);
        if properties.contains_key(&key) {
            continue;
        }
        let mut schema = Map::new();
        schema.insert(
            "type".to_string(),
            json!(if flag.takes_value {
                flag.kind
            } else {
                "boolean"
            }),
        );
        if !flag.description.trim().is_empty() {
            schema.insert("description".to_string(), json!(flag.description.trim()));
        }
        let flag_text = flag
            .long
            .as_ref()
            .map(|long| format!("--{long}"))
            .unwrap_or_else(|| format!("-{}", flag.short.clone().unwrap_or_else(|| flag.key.clone())));
        schema.insert("x-flag".to_string(), json!(flag_text));
        properties.insert(key, Value::Object(schema));
    }

    let mut object = Map::new();
    object.insert("type".to_string(), json!("object"));
    object.insert(
        "properties".to_string(),
        Value::Object(properties.into_iter().collect()),
    );
    object.insert("required".to_string(), json!(required));
    (Value::Object(object), template)
}

fn suggest_cli_name(command: &str) -> String {
    let stem = std::path::Path::new(command)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(command);
    let mut name = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_lowercase());
        } else if !name.ends_with('-') && !name.is_empty() {
            name.push('-');
        }
    }
    let name: String = name.trim_matches('-').chars().take(32).collect();
    if name.is_empty() {
        return "cli-tool".to_string();
    }
    if wc_tools::validate_cli_tool_name(&name).is_ok() {
        name
    } else {
        format!(
            "cli-{}",
            name.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric())
        )
    }
}

fn suggest_cli_risk(command: &str) -> &'static str {
    let stem = std::path::Path::new(command)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(command)
        .to_ascii_lowercase();
    if matches!(
        stem.as_str(),
        "rm" | "rmdir"
            | "del"
            | "erase"
            | "format"
            | "dd"
            | "mkfs"
            | "shutdown"
            | "reg"
            | "regedit"
    ) {
        "high"
    } else {
        "medium"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOBUSTER_DIR_HELP: &str = r#"Uses directory/file enumeration mode

Usage: cli-gobuster.exe dir [OPTIONS] --wordlist <WORDLIST> --url <URL>

Options:
  -w, --wordlist <WORDLIST>
          Path to the wordlist. Set to - to use STDIN
  -t, --threads <THREADS>
          Number of concurrent threads [default: 10]
  -q, --quiet
          Don't print the banner and other noise
      --no-progress
          Don't display progress [alias: --np]
  -u, --url <URL>
          The target URL
"#;

    const GOBUSTER_ROOT_HELP: &str = r#"cli-gobuster 0.1.0 (gobuster 3.8.2 compatible)
A fast directory/file & DNS busting tool

Usage: cli-gobuster.exe <COMMAND>

Commands:
  dir    Uses directory/file enumeration mode
  vhost  Uses VHOST enumeration mode
  dns    Uses DNS subdomain enumeration mode
  help   Print this message or the help of the given subcommand(s)
"#;

    const AMASS_ENUM_HELP: &str = r#"        +o&&&&+.                                                    +oooo.
                                                                      v5.1.3
                                           OWASP Amass Project - @owaspamass
                         In-depth Attack Surface Mapping and Asset Discovery


Usage: cli-amass.exe enum [options] -d DOMAIN

  -active
    	Attempt zone transfers and certificate name grabs
  -addr string
    	IPs and ranges (192.168.1.1-254) separated by commas
  -d string
    	Domain names separated by commas (can be used multiple times)
  -max-depth int
    	Maximum number of subdomain labels for brute forcing
  -h
    	Show the program usage message
  -help
    	Show the program usage message
"#;

    const AMASS_ROOT_HELP: &str = "        .+++:.            :                             .+++.\nUsage: cli-amass [assoc|engine|enum|i2y|isready|subs|track|viz] [options]\n\n  -h\n    \tShow the program usage message\n  -help\n    \tShow the program usage message\n  -version\n    \tPrint the Amass version number\n\nSubcommands:\n\n\tassoc \tQuery the OAM along the walk defined by the triples\n\tengine\tRun the Amass collection engine to populate the OAM database\n\tenum \tInterface with the engine that performs enumerations\n";

    const ZWORD_INSPECT_HELP: &str = r#"Inspect an artifact or list archive members without extracting them

Usage: zword.exe inspect [OPTIONS] <PATH>

Arguments:
  <PATH>  

Options:
      --offset <OFFSET>  [default: 0]
      --limit <LIMIT>    [default: 100]
      --pe-detail        Print every PE header field (TLS, load configuration, debug entries) instead of the summary
  -h, --help             Print help
"#;

    #[test]
    fn clap_two_line_flags_and_required_usage_make_template() {
        let parsed = parse_help(GOBUSTER_DIR_HELP, Some("dir"));
        assert_eq!(parsed.description, "Uses directory/file enumeration mode");
        assert_eq!(parsed.template, "dir --wordlist {{wordlist}} --url {{url}}");
        let properties = parsed.params["properties"].as_object().unwrap();
        assert_eq!(properties["wordlist"]["type"], "string");
        assert!(
            properties["wordlist"]["description"]
                .as_str()
                .unwrap()
                .contains("Path to the wordlist")
        );
        assert_eq!(properties["url"]["type"], "string");
        assert_eq!(properties["threads"]["type"], "string");
        assert_eq!(properties["quiet"]["type"], "boolean");
        assert_eq!(properties["no_progress"]["type"], "boolean");
        assert!(!properties.contains_key("help"), "help flag 不应进 schema");
        let required = parsed.params["required"].as_array().unwrap();
        assert!(required.iter().any(|item| item == "wordlist"));
        assert!(required.iter().any(|item| item == "url"));
        // args_template 可直接按空白切分保存为 argv
        assert_eq!(
            parsed.template.split_whitespace().collect::<Vec<_>>(),
            vec!["dir", "--wordlist", "{{wordlist}}", "--url", "{{url}}"]
        );
    }

    #[test]
    fn go_flag_style_two_line_descriptions_and_usage_required() {
        let parsed = parse_help(AMASS_ENUM_HELP, Some("enum"));
        assert!(
            parsed
                .description
                .contains("In-depth Attack Surface Mapping"),
            "desc={}",
            parsed.description
        );
        assert_eq!(parsed.template, "enum -d {{domain}}");
        let properties = parsed.params["properties"].as_object().unwrap();
        assert_eq!(properties["domain"]["type"], "string");
        assert!(
            properties["domain"]["description"]
                .as_str()
                .unwrap()
                .contains("Domain names")
        );
        assert_eq!(properties["active"]["type"], "boolean");
        assert!(
            properties["active"]["description"]
                .as_str()
                .unwrap()
                .contains("zone transfers")
        );
        assert_eq!(properties["addr"]["type"], "string");
        assert_eq!(properties["max_depth"]["type"], "integer");
        assert!(
            properties["max_depth"]["description"]
                .as_str()
                .unwrap()
                .contains("Maximum number of subdomain labels")
        );
        assert!(!properties.contains_key("help"));
    }

    #[test]
    fn subcommands_section_parsed_for_go_and_clap_roots() {
        let root = parse_help(AMASS_ROOT_HELP, None);
        let names: Vec<&str> = root
            .subcommands
            .iter()
            .map(|sub| sub.name.as_str())
            .collect();
        assert_eq!(names, vec!["assoc", "engine", "enum"]);
        assert!(root.subcommands[0].description.contains("Query the OAM"));

        let gobuster = parse_help(GOBUSTER_ROOT_HELP, None);
        let names: Vec<&str> = gobuster
            .subcommands
            .iter()
            .map(|sub| sub.name.as_str())
            .collect();
        assert_eq!(names, vec!["dir", "vhost", "dns"], "help 子命令应被过滤");
        assert!(
            gobuster.subcommands[0]
                .description
                .contains("directory/file")
        );
    }

    #[test]
    fn clap_single_line_flags_and_positional_required() {
        let parsed = parse_help(ZWORD_INSPECT_HELP, Some("inspect"));
        assert_eq!(
            parsed.description,
            "Inspect an artifact or list archive members without extracting them"
        );
        assert_eq!(parsed.template, "inspect {{path}}");
        let properties = parsed.params["properties"].as_object().unwrap();
        assert_eq!(properties["path"]["type"], "string");
        assert_eq!(properties["offset"]["type"], "string");
        assert_eq!(properties["offset"]["description"], "[default: 0]");
        assert_eq!(properties["pe_detail"]["type"], "boolean");
        assert!(
            parsed.params["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == "path")
        );
        assert!(!properties.contains_key("help"));
    }

    #[test]
    fn ansi_codes_are_stripped() {
        let colored = "\u{1b}[1;32mUsage:\u{1b}[0m prog [OPTIONS] <FILE>\n\u{1b}[36m  -x, --extra <VAL>  extra value\u{1b}[0m\n";
        let clean = strip_ansi(colored);
        let parsed = parse_help(&clean, None);
        let properties = parsed.params["properties"].as_object().unwrap();
        assert!(properties.contains_key("extra"));
        assert!(properties.contains_key("file"));
    }
}
