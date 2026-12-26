//! 内置工具实现（M1）：`read` / `write` / `edit` / `grep` / `find` / `ls` / `bash` / `powershell`。

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use wc_core::ErrorCode;

use crate::registry::{Tool, ToolOutcome, ToolSpec, ToolStatus};
use crate::risk::RiskLevel;
use crate::scope::{ScopeError, ToolContext, resolve_in_scope};
use crate::truncate::truncate_for_model;

/// 跳过遍历的目录名。
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "target", ".wind-chalk", "dist"];
/// 单个子进程输出上限（字节）。
const CHILD_OUTPUT_CAP: usize = 1024 * 1024;
/// grep/find 的结果上限。
const MAX_RESULTS: usize = 200;

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn bad_args(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(ErrorCode::ToolArgs, message)
}

fn scope_error(error: ScopeError) -> ToolOutcome {
    ToolOutcome::failed(ErrorCode::ScopeViolation, error.to_string())
}

fn io_error(context: &str, error: std::io::Error) -> ToolOutcome {
    ToolOutcome::failed(ErrorCode::Internal, format!("{context}: {error}"))
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|value| value.as_str())
}

// ---------------------------------------------------------------- read

/// `read`：读文件（可选行范围）。
pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "读取工作目录内的文件文本；offset/limit 用于分段读取大文件。".into(),
            parameters: schema(
                json!({
                    "path": { "type": "string", "description": "相对工作目录的路径" },
                    "offset": { "type": "integer", "description": "起始行号（从 1 开始）" },
                    "limit": { "type": "integer", "description": "最多读取多少行" }
                }),
                &["path"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(path) = str_arg(&args, "path") else {
            return bad_args("缺少参数 path");
        };
        let resolved = match resolve_in_scope(ctx, path) {
            Ok(resolved) => resolved,
            Err(error) => return scope_error(error),
        };
        let bytes = match tokio::fs::read(&resolved).await {
            Ok(bytes) => bytes,
            Err(error) => return io_error(&format!("读取 {path} 失败"), error),
        };
        let text = String::from_utf8_lossy(&bytes).to_string();
        let offset = args.get("offset").and_then(|value| value.as_u64());
        let limit = args.get("limit").and_then(|value| value.as_u64());

        let text = if offset.is_some() || limit.is_some() {
            let start = offset.unwrap_or(1).max(1) as usize;
            let take = limit.unwrap_or(usize::MAX as u64).min(usize::MAX as u64) as usize;
            text.lines()
                .skip(start - 1)
                .take(take)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            text
        };
        ToolOutcome::ok(text)
    }
}

// ---------------------------------------------------------------- write

/// `write`：写文件（覆盖）。
pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "把内容写入工作目录内的文件（会覆盖已有内容，父目录不存在时自动创建）。"
                .into(),
            parameters: schema(
                json!({
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                }),
                &["path", "content"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let (Some(path), Some(content)) = (str_arg(&args, "path"), str_arg(&args, "content"))
        else {
            return bad_args("缺少参数 path 或 content");
        };
        // 服务层注入会话输出目录时，相对路径默认落到 `output_dir`（产物按会话隔离）。
        let output_base = ctx.output_dir.clone().filter(|_dir| {
            let raw = std::path::Path::new(path);
            !raw.is_absolute()
        });
        let resolved = match output_base {
            Some(dir) => {
                let scoped = ToolContext::new(&dir)
                    .with_allow_dirs(vec![ctx.workdir.clone()])
                    .with_output_dir(None);
                match resolve_in_scope(&scoped, path) {
                    Ok(resolved) => resolved,
                    Err(error) => return scope_error(error),
                }
            }
            None => match resolve_in_scope(ctx, path) {
                Ok(resolved) => resolved,
                Err(error) => return scope_error(error),
            },
        };
        if let Some(parent) = resolved.parent()
            && let Err(error) = tokio::fs::create_dir_all(parent).await
        {
            return io_error("创建父目录失败", error);
        }
        if let Err(error) = tokio::fs::write(&resolved, content.as_bytes()).await {
            return io_error(&format!("写入 {path} 失败"), error);
        }
        let shown = resolved
            .strip_prefix(&ctx.workdir)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| resolved.to_string_lossy().to_string());
        ToolOutcome::ok(format!("已写入 {shown}（{} 字节）", content.len()))
    }
}

// ---------------------------------------------------------------- edit

/// `edit`：唯一匹配的精确替换。
pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "把文件里唯一出现的一段文本替换成新文本；匹配不到或多处匹配都会失败。"
                .into(),
            parameters: schema(
                json!({
                    "path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" }
                }),
                &["path", "old_string", "new_string"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let (Some(path), Some(old), Some(new)) = (
            str_arg(&args, "path"),
            str_arg(&args, "old_string"),
            str_arg(&args, "new_string"),
        ) else {
            return bad_args("缺少参数 path / old_string / new_string");
        };
        if old.is_empty() {
            return bad_args("old_string 不能为空");
        }
        // 若相对路径在会话输出目录里存在，优先改输出目录里的产物文件。
        let output_hit = ctx.output_dir.as_ref().filter(|dir| {
            let raw = std::path::Path::new(path);
            !raw.is_absolute() && dir.join(raw).is_file()
        });
        let resolved = match output_hit {
            Some(dir) => {
                let scoped = ToolContext::new(dir)
                    .with_allow_dirs(vec![ctx.workdir.clone()])
                    .with_output_dir(None);
                match resolve_in_scope(&scoped, path) {
                    Ok(resolved) => resolved,
                    Err(error) => return scope_error(error),
                }
            }
            None => match resolve_in_scope(ctx, path) {
                Ok(resolved) => resolved,
                Err(error) => return scope_error(error),
            },
        };
        let original = match tokio::fs::read_to_string(&resolved).await {
            Ok(text) => text,
            Err(error) => return io_error(&format!("读取 {path} 失败"), error),
        };
        let occurrences = original.matches(old).count();
        if occurrences == 0 {
            return ToolOutcome::failed(
                ErrorCode::ToolArgs,
                format!("在 {path} 里没找到要替换的文本（old_string）"),
            );
        }
        if occurrences > 1 {
            return ToolOutcome::failed(
                ErrorCode::ToolArgs,
                format!("在 {path} 里匹配到 {occurrences} 处，请提供更长的唯一片段"),
            );
        }
        let updated = original.replacen(old, new, 1);
        if let Err(error) = tokio::fs::write(&resolved, updated.as_bytes()).await {
            return io_error(&format!("写入 {path} 失败"), error);
        }
        ToolOutcome::ok(format!("已编辑 {path}（替换 1 处）"))
    }
}

// ---------------------------------------------------------------- grep

/// `grep`：按正则/字面量搜索文件内容。
pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "在工作目录内搜索文件内容，输出 `路径:行号: 内容`；默认按正则匹配。"
                .into(),
            parameters: schema(
                json!({
                    "pattern": { "type": "string" },
                    "path": { "type": "string", "description": "可选：文件或目录（默认工作目录）" },
                    "literal": { "type": "boolean", "description": "true 时按字面量匹配" },
                    "ignore_case": { "type": "boolean" }
                }),
                &["pattern"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(pattern) = str_arg(&args, "pattern") else {
            return bad_args("缺少参数 pattern");
        };
        let literal = args
            .get("literal")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let ignore_case = args
            .get("ignore_case")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let source = if literal {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        let matcher = match regex::RegexBuilder::new(&source)
            .case_insensitive(ignore_case)
            .build()
        {
            Ok(matcher) => matcher,
            Err(error) => return bad_args(format!("正则不合法: {error}")),
        };

        let root = match str_arg(&args, "path") {
            Some(path) => match resolve_in_scope(ctx, path) {
                Ok(resolved) => resolved,
                Err(error) => return scope_error(error),
            },
            None => match resolve_in_scope(ctx, ".") {
                Ok(resolved) => resolved,
                Err(error) => return scope_error(error),
            },
        };

        let files = match collect_files(&root, &root) {
            Ok(files) => files,
            Err(error) => return io_error("遍历目录失败", error),
        };

        let mut hits: Vec<String> = Vec::new();
        for file in files {
            if hits.len() >= MAX_RESULTS {
                break;
            }
            let Ok(bytes) = tokio::fs::read(&file).await else {
                continue;
            };
            if is_binary(&bytes) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let display = display_path(&root, &file);
            for (index, line) in text.lines().enumerate() {
                if matcher.is_match(line) {
                    hits.push(format!("{display}:{}: {}", index + 1, truncate_line(line)));
                    if hits.len() >= MAX_RESULTS {
                        break;
                    }
                }
            }
        }

        if hits.is_empty() {
            return ToolOutcome::ok("没有匹配结果");
        }
        let mut output = hits.join("\n");
        if hits.len() >= MAX_RESULTS {
            output.push_str(&format!(
                "\n…（只显示前 {MAX_RESULTS} 条匹配，可缩小 path 范围）"
            ));
        }
        ToolOutcome::ok(output)
    }
}

// ---------------------------------------------------------------- find

/// `find`：按文件名 glob 查找文件。
pub struct FindTool;

#[async_trait]
impl Tool for FindTool {
    fn name(&self) -> &str {
        "find"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "find".into(),
            description: "按文件名匹配查找文件（支持 * 和 ? 通配），返回相对路径列表。".into(),
            parameters: schema(
                json!({
                    "pattern": { "type": "string", "description": "文件名模式，如 *.rs 或 main.*" },
                    "path": { "type": "string", "description": "可选：起始目录（默认工作目录）" }
                }),
                &["pattern"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(pattern) = str_arg(&args, "pattern") else {
            return bad_args("缺少参数 pattern");
        };
        let root = match str_arg(&args, "path") {
            Some(path) => match resolve_in_scope(ctx, path) {
                Ok(resolved) => resolved,
                Err(error) => return scope_error(error),
            },
            None => match resolve_in_scope(ctx, ".") {
                Ok(resolved) => resolved,
                Err(error) => return scope_error(error),
            },
        };
        let files = match collect_files(&root, &root) {
            Ok(files) => files,
            Err(error) => return io_error("遍历目录失败", error),
        };
        let mut found: Vec<String> = Vec::new();
        for file in files {
            let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if glob_match(pattern, name) {
                found.push(display_path(&root, &file));
                if found.len() >= MAX_RESULTS {
                    break;
                }
            }
        }
        found.sort();
        if found.is_empty() {
            return ToolOutcome::ok("没有匹配的文件");
        }
        let mut output = found.join("\n");
        if found.len() >= MAX_RESULTS {
            output.push_str(&format!("\n…（只显示前 {MAX_RESULTS} 个文件）"));
        }
        ToolOutcome::ok(output)
    }
}

// ---------------------------------------------------------------- ls

/// `ls`：列目录（不递归）。
pub struct LsTool;

#[async_trait]
impl Tool for LsTool {
    fn name(&self) -> &str {
        "ls"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ls".into(),
            description: "列出目录内容（名称 / 类型 / 大小），不递归。".into(),
            parameters: schema(
                json!({
                    "path": { "type": "string", "description": "可选：目录（默认工作目录）" }
                }),
                &[],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let target = str_arg(&args, "path").unwrap_or(".");
        let resolved = match resolve_in_scope(ctx, target) {
            Ok(resolved) => resolved,
            Err(error) => return scope_error(error),
        };
        let mut entries = match tokio::fs::read_dir(&resolved).await {
            Ok(entries) => entries,
            Err(error) => return io_error(&format!("列出 {target} 失败"), error),
        };
        let mut lines: Vec<String> = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            let metadata = entry.metadata().await.ok();
            let is_dir = metadata.as_ref().is_some_and(|meta| meta.is_dir());
            let line = if is_dir {
                format!("d  {name}/")
            } else {
                let bytes = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
                format!("f  {name}  ({bytes} B)")
            };
            lines.push(line);
        }
        lines.sort();
        if lines.is_empty() {
            return ToolOutcome::ok("（空目录）");
        }
        ToolOutcome::ok(lines.join("\n"))
    }
}

// ---------------------------------------------------------------- bash / powershell

/// `bash`：在 shell 里执行命令。
pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "在工作目录里执行 shell 命令，返回标准输出/标准错误与退出码。".into(),
            parameters: schema(
                json!({
                    "command": { "type": "string" },
                    "timeout_seconds": { "type": "integer", "description": "可选：本次命令的超时秒数" }
                }),
                &["command"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(command) = str_arg(&args, "command") else {
            return bad_args("缺少参数 command");
        };
        let mut process = if cfg!(windows) {
            let mut process = Command::new("bash");
            process.arg("-lc").arg(command);
            process
        } else {
            let mut process = Command::new("sh");
            process.arg("-lc").arg(command);
            process
        };
        let outcome = run_shell(ctx, &mut process, args.clone()).await;
        // bash 在 Windows 上可能不存在：给出可操作提示而不是裸 IO 错误。
        if outcome.error_code == Some(ErrorCode::Internal)
            && outcome.output.contains("program not found")
            && cfg!(windows)
        {
            return ToolOutcome::failed(
                ErrorCode::ToolArgs,
                "本机没有可用的 bash；请改用 powershell 工具",
            );
        }
        outcome
    }
}

/// `powershell`：在 PowerShell 里执行命令。
pub struct PowerShellTool;

#[async_trait]
impl Tool for PowerShellTool {
    fn name(&self) -> &str {
        "powershell"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "powershell".into(),
            description: "在工作目录里用 PowerShell 执行命令，返回标准输出/标准错误与退出码。"
                .into(),
            parameters: schema(
                json!({
                    "command": { "type": "string" },
                    "timeout_seconds": { "type": "integer", "description": "可选：本次命令的超时秒数" }
                }),
                &["command"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(command) = str_arg(&args, "command") else {
            return bad_args("缺少参数 command");
        };
        let mut process = if cfg!(windows) {
            let mut process = Command::new("powershell");
            process.args(["-NoProfile", "-NonInteractive", "-Command"]);
            process.arg(command);
            process
        } else {
            let mut process = Command::new("pwsh");
            process.args(["-NoProfile", "-Command"]);
            process.arg(command);
            process
        };
        run_shell(ctx, &mut process, args.clone()).await
    }
}

async fn run_shell(ctx: &ToolContext, process: &mut Command, args: Value) -> ToolOutcome {
    run_external_shell(ctx, process, args).await
}

/// 跑一个外部进程（不经过 shell）：用于 bash / powershell 与 CLI-tool。
///
/// 统一处理：工作目录、stdout/stderr 上限、超时、取消与服务树回收。
pub async fn run_external_shell(
    ctx: &ToolContext,
    process: &mut Command,
    args: Value,
) -> ToolOutcome {
    let started = std::time::Instant::now();
    let requested = args
        .get("timeout_seconds")
        .and_then(|value| value.as_u64())
        .map(Duration::from_secs);
    let limit = match requested {
        Some(requested) => requested.min(ctx.timeout),
        None => ctx.timeout,
    };

    process
        .current_dir(&ctx.workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ToolOutcome::failed(ErrorCode::Internal, format!("启动子进程失败: {error}"));
        }
    };

    // Windows：把子进程放进 Job Object（KILL_ON_JOB_CLOSE），超时/取消/结束时杀整棵进程树，
    // 不依赖外部 taskkill.exe。
    let job = attach_job(&child);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(read_capped(stdout, CHILD_OUTPUT_CAP));
    let err_task = tokio::spawn(read_capped(stderr, CHILD_OUTPUT_CAP));

    let cancelled = ctx.cancel.cancelled();
    tokio::pin!(cancelled);

    let status = tokio::select! {
        _ = &mut cancelled => {
            terminate_job(job.as_ref());
            kill_tree(&mut child).await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return ToolOutcome::cancelled();
        }
        result = tokio::time::timeout(limit, child.wait()) => {
            match result {
                Ok(Ok(status)) => status,
                Ok(Err(error)) => {
                    terminate_job(job.as_ref());
                    out_task.abort();
                    err_task.abort();
                    return ToolOutcome::failed(ErrorCode::Internal, format!("等待子进程失败: {error}"));
                }
                Err(_) => {
                    terminate_job(job.as_ref());
                    kill_tree(&mut child).await;
                    let _ = child.wait().await;
                    out_task.abort();
                    err_task.abort();
                    return ToolOutcome::timeout(format!(
                        "命令超过 {} 秒未结束，已终止",
                        limit.as_secs()
                    ));
                }
            }
        }
    };

    // 正常退出后仍可能有孙进程继承管道句柄：限时收集输出，避免无限等 EOF 挂死。
    let stdout_bytes = collect_output(out_task).await;
    let stderr_bytes = collect_output(err_task).await;
    // 结束：job 离开作用域时关闭句柄（KILL_ON_JOB_CLOSE 会清掉残留孙进程）。
    drop(job);
    let exit_code = status.code().unwrap_or(-1);
    let stdout_text = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).to_string();

    let mut output = String::new();
    if !stdout_text.is_empty() {
        output.push_str(&stdout_text);
    }
    if !stderr_text.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("[stderr]\n");
        output.push_str(&stderr_text);
    }
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(&format!("[exit code: {exit_code}]"));

    let truncated = truncate_for_model(&output);
    let duration_ms = started.elapsed().as_millis() as u64;
    if exit_code == 0 {
        ToolOutcome {
            status: ToolStatus::Ok,
            output: truncated.text,
            truncated: truncated.truncated,
            duration_ms,
            error_code: None,
        }
    } else {
        ToolOutcome {
            status: ToolStatus::Failed,
            output: truncated.text,
            truncated: truncated.truncated,
            duration_ms,
            error_code: Some(ErrorCode::ToolArgs),
        }
    }
}

/// 限时收集子进程输出任务（2s 内没到 EOF 就取消读取并取回已收到的部分）。
async fn collect_output(
    mut task: tokio::task::JoinHandle<Vec<u8>>,
) -> Vec<u8> {
    match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            task.abort();
            Vec::new()
        }
    }
}

/// Windows Job Object 句柄包装（非 Windows 无此模块）。
#[cfg(windows)]
pub(crate) mod job_object {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub struct JobGuard(HANDLE);
    // HANDLE 可在跨线程的 async 任务中持有。
    unsafe impl Send for JobGuard {}
    unsafe impl Sync for JobGuard {}

    impl JobGuard {
        pub fn attach(child: &tokio::process::Child) -> Option<Self> {
            let raw = child.raw_handle()?;
            Self::from_handle(raw as HANDLE)
        }

        pub fn from_handle(raw: HANDLE) -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 {
                    CloseHandle(job);
                    return None;
                }
                if AssignProcessToJobObject(job, raw) == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self(job))
            }
        }

        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for JobGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
type JobHandle = job_object::JobGuard;
#[cfg(not(windows))]
struct JobHandle;

fn attach_job(child: &tokio::process::Child) -> Option<JobHandle> {
    #[cfg(windows)]
    {
        job_object::JobGuard::attach(child)
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        None
    }
}

fn terminate_job(job: Option<&JobHandle>) {
    #[cfg(windows)]
    if let Some(job) = job {
        job.terminate();
    }
    #[cfg(not(windows))]
    {
        let _ = job;
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(reader: Option<R>, cap: usize) -> Vec<u8> {
    let Some(mut reader) = reader else {
        return Vec::new();
    };
    let mut collected = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = cap.saturating_sub(collected.len());
                if room == 0 {
                    break;
                }
                collected.extend_from_slice(&chunk[..read.min(room)]);
            }
        }
    }
    collected
}

/// 杀掉子进程树（Windows: Job Object 已在调用前 Terminate；Unix: 杀掉进程组/子进程）。
async fn kill_tree(child: &mut tokio::process::Child) {
    let Some(pid) = child.id() else {
        let _ = child.kill().await;
        return;
    };
    #[cfg(unix)]
    {
        // 先杀进程组（子进程可能自己再 fork），再兜底杀直接子进程。
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    let _ = pid;
    let _ = child.kill().await;
}

// ---------------------------------------------------------------- helpers

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|byte| *byte == 0)
}

fn truncate_line(line: &str) -> String {
    if line.chars().count() <= 300 {
        line.to_string()
    } else {
        line.chars().take(300).collect::<String>() + "…"
    }
}

fn display_path(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

/// 递归收集文件（跳过 `SKIP_DIRS`），最多 5000 个。
fn collect_files(root: &Path, cursor: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![cursor.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if files.len() >= 5000 {
            break;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            if metadata.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                stack.push(path);
            } else if metadata.is_file() {
                files.push(path);
                if files.len() >= 5000 {
                    break;
                }
            }
        }
    }
    let _ = root;
    Ok(files)
}

/// 极简 glob：`*` 匹配任意串，`?` 匹配单字符。
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = p;
            mark = t;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src").join("main.rs"),
            "fn main() {\n    println!(\"hi\");\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("README.md"), "# demo\nhello world\n").unwrap();
        let ctx = ToolContext::new(&root);
        (dir, ctx)
    }

    #[tokio::test]
    async fn read_returns_file_text_and_supports_ranges() {
        let (_dir, ctx) = workspace();
        let outcome = ReadTool.call(&ctx, json!({ "path": "src/main.rs" })).await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(outcome.output.contains("fn main()"));

        let partial = ReadTool
            .call(
                &ctx,
                json!({ "path": "src/main.rs", "offset": 2, "limit": 1 }),
            )
            .await;
        assert_eq!(partial.output.trim(), "println!(\"hi\");");
    }

    #[tokio::test]
    async fn read_rejects_paths_outside_workdir() {
        let (_dir, ctx) = workspace();
        let outcome = ReadTool
            .call(&ctx, json!({ "path": "../../etc/passwd" }))
            .await;
        assert_eq!(outcome.status, ToolStatus::Failed);
        assert_eq!(outcome.error_code, Some(ErrorCode::ScopeViolation));
    }

    #[tokio::test]
    async fn write_creates_file_and_parent_dirs() {
        let (_dir, ctx) = workspace();
        let outcome = WriteTool
            .call(
                &ctx,
                json!({ "path": "nested/dir/out.txt", "content": "hello" }),
            )
            .await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        let written = std::fs::read_to_string(ctx.workdir.join("nested/dir/out.txt")).unwrap();
        assert_eq!(written, "hello");
    }

    #[tokio::test]
    async fn edit_requires_unique_match() {
        let (_dir, ctx) = workspace();
        // 唯一匹配 → 成功
        let ok = EditTool
            .call(
                &ctx,
                json!({ "path": "README.md", "old_string": "hello world", "new_string": "hi" }),
            )
            .await;
        assert!(ok.is_ok(), "{}", ok.output);
        assert_eq!(
            std::fs::read_to_string(ctx.workdir.join("README.md")).unwrap(),
            "# demo\nhi\n"
        );

        // 找不到 → 失败
        let missing = EditTool
            .call(
                &ctx,
                json!({ "path": "README.md", "old_string": "nope", "new_string": "x" }),
            )
            .await;
        assert_eq!(missing.status, ToolStatus::Failed);
        assert!(missing.output.contains("没找到"));

        // 多处匹配 → 失败
        std::fs::write(ctx.workdir.join("dup.txt"), "aa\naa\n").unwrap();
        let ambiguous = EditTool
            .call(
                &ctx,
                json!({ "path": "dup.txt", "old_string": "aa", "new_string": "b" }),
            )
            .await;
        assert_eq!(ambiguous.status, ToolStatus::Failed);
        assert!(ambiguous.output.contains("2 处"), "{}", ambiguous.output);
    }

    #[tokio::test]
    async fn grep_finds_matching_lines_with_line_numbers() {
        let (_dir, ctx) = workspace();
        let outcome = GrepTool.call(&ctx, json!({ "pattern": "hello" })).await;
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(
            outcome.output.contains("README.md:2: hello world"),
            "{}",
            outcome.output
        );

        // 正则生效（ignore_case 默认关闭）
        let regex = GrepTool
            .call(&ctx, json!({ "pattern": "fn\\s+main" }))
            .await;
        assert!(regex.output.contains("src/main.rs:1:"), "{}", regex.output);
        let no_match = GrepTool.call(&ctx, json!({ "pattern": "HELLO" })).await;
        assert!(no_match.output.contains("没有匹配"), "{}", no_match.output);

        // literal 模式把元字符当普通文本
        let literal = GrepTool
            .call(
                &ctx,
                json!({ "pattern": "println!(\"hi\")", "literal": true }),
            )
            .await;
        assert!(
            literal.output.contains("src/main.rs:2:"),
            "{}",
            literal.output
        );
    }

    #[tokio::test]
    async fn grep_rejects_invalid_regex() {
        let (_dir, ctx) = workspace();
        let outcome = GrepTool.call(&ctx, json!({ "pattern": "(" })).await;
        assert_eq!(outcome.status, ToolStatus::Failed);
        assert!(outcome.output.contains("正则不合法"), "{}", outcome.output);
    }

    #[tokio::test]
    async fn find_matches_globs_and_skips_heavy_dirs() {
        let (_dir, ctx) = workspace();
        std::fs::create_dir_all(ctx.workdir.join("node_modules").join("pkg")).unwrap();
        std::fs::write(ctx.workdir.join("node_modules/pkg/index.js"), "x").unwrap();

        let rust_files = FindTool.call(&ctx, json!({ "pattern": "*.rs" })).await;
        assert!(
            rust_files.output.contains("src/main.rs"),
            "{}",
            rust_files.output
        );

        let all_js = FindTool.call(&ctx, json!({ "pattern": "*.js" })).await;
        assert!(
            all_js.output.contains("没有匹配"),
            "node_modules 应被跳过: {}",
            all_js.output
        );

        let question = FindTool.call(&ctx, json!({ "pattern": "READ?E.md" })).await;
        assert!(question.output.contains("README.md"), "{}", question.output);
    }

    #[tokio::test]
    async fn ls_lists_entries_sorted() {
        let (_dir, ctx) = workspace();
        let outcome = LsTool.call(&ctx, json!({})).await;
        assert!(outcome.is_ok());
        let lines: Vec<&str> = outcome.output.lines().collect();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("d") && line.contains("src/")),
            "{:?}",
            lines
        );
        assert!(
            lines.iter().any(|line| line.contains("README.md")),
            "{:?}",
            lines
        );
    }

    #[tokio::test]
    async fn shell_tool_reports_exit_code_and_output() {
        let (_dir, ctx) = workspace();
        let outcome = if cfg!(windows) {
            PowerShellTool
                .call(&ctx, json!({ "command": "Write-Output 'hello from ps'" }))
                .await
        } else {
            BashTool
                .call(&ctx, json!({ "command": "echo hello from sh" }))
                .await
        };
        assert!(outcome.is_ok(), "{}", outcome.output);
        assert!(outcome.output.contains("hello"), "{}", outcome.output);
        assert!(
            outcome.output.contains("[exit code: 0]"),
            "{}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn shell_tool_marks_nonzero_exit_as_failed_with_output() {
        let (_dir, ctx) = workspace();
        let outcome = if cfg!(windows) {
            PowerShellTool
                .call(&ctx, json!({ "command": "exit 3" }))
                .await
        } else {
            BashTool.call(&ctx, json!({ "command": "exit 3" })).await
        };
        assert_eq!(outcome.status, ToolStatus::Failed);
        assert!(
            outcome.output.contains("[exit code: 3]"),
            "{}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn shell_tool_times_out_and_kills_child() {
        let (_dir, ctx) = workspace();
        let ctx = ctx.with_timeout(Duration::from_millis(600));
        let outcome = if cfg!(windows) {
            PowerShellTool
                .call(&ctx, json!({ "command": "Start-Sleep -Seconds 30" }))
                .await
        } else {
            BashTool.call(&ctx, json!({ "command": "sleep 30" })).await
        };
        assert_eq!(outcome.status, ToolStatus::Timeout, "{}", outcome.output);
        assert_eq!(outcome.error_code, Some(ErrorCode::ToolTimeout));
        assert!(outcome.output.contains("已终止"), "{}", outcome.output);
    }

    #[tokio::test]
    async fn shell_tool_honours_cancellation() {
        let (_dir, ctx) = workspace();
        let token = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            token.cancel();
        });
        let outcome = if cfg!(windows) {
            PowerShellTool
                .call(&ctx, json!({ "command": "Start-Sleep -Seconds 30" }))
                .await
        } else {
            BashTool.call(&ctx, json!({ "command": "sleep 30" })).await
        };
        assert_eq!(outcome.status, ToolStatus::Cancelled, "{}", outcome.output);
    }

    #[tokio::test]
    async fn shell_tool_runs_inside_workdir() {
        let (_dir, ctx) = workspace();
        let outcome = if cfg!(windows) {
            PowerShellTool
                .call(&ctx, json!({ "command": "(Get-Location).Path" }))
                .await
        } else {
            BashTool.call(&ctx, json!({ "command": "pwd" })).await
        };
        assert!(outcome.is_ok(), "{}", outcome.output);
        let expected = ctx
            .workdir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(outcome.output.contains(&expected), "{}", outcome.output);
    }

    #[test]
    fn glob_matching_rules() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "main.ts"));
        assert!(glob_match("READ?E.md", "README.md"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYY"));
    }

    #[test]
    fn binary_detection_sees_nul_bytes() {
        assert!(is_binary(b"abc\0def"));
        assert!(!is_binary(b"plain text"));
    }
}
