//! 持久交互式 PTY 会话（Windows ConPTY / Unix openpty），全部自研实现。
//!
//! 句柄生命周期：创建后归属 `PtyChild` 或读写线程；`PtyChild::close`（及 `Drop`）终止
//! 子进程、关闭伪控制台与句柄，读写线程随管道 EOF 退出。无裸指针跨线程传递。

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::registry::{Tool, ToolOutcome, ToolSpec};
use crate::risk::RiskLevel;
use crate::scope::ToolContext;

const MAX_OUTPUT_BUFFER: usize = 256 * 1024;
const MAX_SESSIONS: usize = 16;
const MAX_INPUT_BYTES: usize = 64 * 1024;

type OutputQueue = Arc<Mutex<VecDeque<u8>>>;

struct PtySession {
    id: String,
    command: String,
    created_at: String,
    input: std::sync::mpsc::Sender<Vec<u8>>,
    output: OutputQueue,
    child: Arc<PtyChild>,
}

fn sessions() -> &'static Mutex<BTreeMap<String, Arc<PtySession>>> {
    static SESSIONS: OnceLock<Mutex<BTreeMap<String, Arc<PtySession>>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn push_output(queue: &OutputQueue, chunk: Vec<u8>) {
    let mut guard = queue.lock().unwrap();
    let overflow = guard.len() + chunk.len();
    if overflow > MAX_OUTPUT_BUFFER {
        let drop = overflow - MAX_OUTPUT_BUFFER;
        for _ in 0..drop.min(guard.len()) {
            guard.pop_front();
        }
    }
    guard.extend(chunk);
}

fn spawn_session(command: &str, cwd: &std::path::Path) -> Result<Arc<PtySession>, String> {
    let (input_tx, input_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let output: OutputQueue = Arc::new(Mutex::new(VecDeque::new()));
    let child = Arc::new(PtyChild::spawn(command, cwd, input_rx, output.clone())?);
    Ok(Arc::new(PtySession {
        id: wc_core::ids::new_id("sh"),
        command: command.to_string(),
        created_at: wc_core::clock::now_rfc3339(),
        input: input_tx,
        output,
        child,
    }))
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn bad_args(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome::failed(wc_core::ErrorCode::ToolArgs, message)
}

// ---------------------------------------------------------------- tools

pub struct ShellOpenTool;

#[async_trait]
impl Tool for ShellOpenTool {
    fn name(&self) -> &str {
        "shell_open"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_open".into(),
            description: "开启持久交互 PTY 会话（适合 ssh/msfconsole/REPL/密码提示等交互程序），返回会话 ID。".into(),
            parameters: schema(
                json!({
                    "command": { "type": "string", "description": "要在 PTY 里启动的命令" }
                }),
                &["command"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return bad_args("缺少参数 command");
        };
        if command.trim().is_empty() {
            return bad_args("command 不能为空");
        }
        let mut map = sessions().lock().unwrap();
        if map.len() >= MAX_SESSIONS {
            return ToolOutcome::failed(wc_core::ErrorCode::Internal, "交互会话已达上限 16");
        }
        let session = match spawn_session(command, &ctx.workdir) {
            Ok(session) => session,
            Err(error) => return ToolOutcome::failed(wc_core::ErrorCode::Internal, error),
        };
        let id = session.id.clone();
        map.insert(id.clone(), session);
        ToolOutcome::ok(json!({"session_id": id, "command": command}).to_string())
    }
}

pub struct ShellSendTool;

#[async_trait]
impl Tool for ShellSendTool {
    fn name(&self) -> &str {
        "shell_send"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_send".into(),
            description: "向交互会话发送输入（默认自动补换行）。".into(),
            parameters: schema(
                json!({
                    "session_id": { "type": "string" },
                    "text": { "type": "string" },
                    "newline": { "type": "boolean", "description": "默认 true" }
                }),
                &["session_id", "text"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Medium
    }

    async fn call(&self, _ctx: &ToolContext, args: Value) -> ToolOutcome {
        let (Some(id), Some(text)) = (
            args.get("session_id").and_then(Value::as_str),
            args.get("text").and_then(Value::as_str),
        ) else {
            return bad_args("缺少 session_id 或 text");
        };
        if text.len() > MAX_INPUT_BYTES {
            return bad_args("输入超长");
        }
        let map = sessions().lock().unwrap();
        let Some(session) = map.get(id) else {
            return bad_args(format!("会话不存在: {id}"));
        };
        let mut bytes = text.as_bytes().to_vec();
        if args.get("newline").and_then(Value::as_bool).unwrap_or(true) {
            bytes.push(b'\n');
        }
        if session.input.send(bytes).is_err() {
            return ToolOutcome::failed(wc_core::ErrorCode::Internal, "会话输入通道已关闭");
        }
        ToolOutcome::ok(json!({"sent": text.len()}).to_string())
    }
}

pub struct ShellReadTool;

#[async_trait]
impl Tool for ShellReadTool {
    fn name(&self) -> &str {
        "shell_read"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_read".into(),
            description: "读取交互会话当前输出（非阻塞，最多 limit 字节）。".into(),
            parameters: schema(
                json!({
                    "session_id": { "type": "string" },
                    "limit": { "type": "integer", "description": "最多读取字节，默认 16384" }
                }),
                &["session_id"],
            ),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, _ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(id) = args.get("session_id").and_then(Value::as_str) else {
            return bad_args("缺少 session_id");
        };
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(16_384)
            .min(256 * 1024) as usize;
        let map = sessions().lock().unwrap();
        let Some(session) = map.get(id) else {
            return bad_args(format!("会话不存在: {id}"));
        };
        let mut queue = session.output.lock().unwrap();
        let take = limit.min(queue.len());
        let bytes: Vec<u8> = (0..take).filter_map(|_| queue.pop_front()).collect();
        let text = String::from_utf8_lossy(&bytes).to_string();
        ToolOutcome::ok(
            json!({
                "session_id": id,
                "output": text,
                "buffered": queue.len(),
                "alive": session.child.alive(),
            })
            .to_string(),
        )
    }
}

pub struct ShellCloseTool;

#[async_trait]
impl Tool for ShellCloseTool {
    fn name(&self) -> &str {
        "shell_close"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_close".into(),
            description: "关闭交互会话并终止其子进程树。".into(),
            parameters: schema(json!({"session_id": {"type": "string"}}), &["session_id"]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, _ctx: &ToolContext, args: Value) -> ToolOutcome {
        let Some(id) = args.get("session_id").and_then(Value::as_str) else {
            return bad_args("缺少 session_id");
        };
        let removed = sessions().lock().unwrap().remove(id);
        match removed {
            Some(session) => {
                session.child.close();
                ToolOutcome::ok(json!({"closed": id}).to_string())
            }
            None => bad_args(format!("会话不存在: {id}")),
        }
    }
}

pub struct ShellListTool;

#[async_trait]
impl Tool for ShellListTool {
    fn name(&self) -> &str {
        "shell_list"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_list".into(),
            description: "列出当前所有交互 PTY 会话。".into(),
            parameters: schema(json!({}), &[]),
        }
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, _ctx: &ToolContext, _args: Value) -> ToolOutcome {
        let map = sessions().lock().unwrap();
        let items: Vec<Value> = map
            .values()
            .map(|session| {
                json!({
                    "session_id": session.id,
                    "command": session.command,
                    "created_at": session.created_at,
                    "alive": session.child.alive(),
                    "buffered": session.output.lock().unwrap().len(),
                })
            })
            .collect();
        ToolOutcome::ok(json!({"sessions": items}).to_string())
    }
}

pub fn all_pty_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ShellOpenTool),
        Arc::new(ShellSendTool),
        Arc::new(ShellReadTool),
        Arc::new(ShellCloseTool),
        Arc::new(ShellListTool),
    ]
}

// ---------------------------------------------------------------- platform: Windows ConPTY

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Storage::FileSystem::{ReadFile, WriteFile},
        System::{
            Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON},
            Pipes::CreatePipe,
            Threading::{
                CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
                GetExitCodeProcess, InitializeProcThreadAttributeList, PROCESS_INFORMATION,
                ProcThreadAttributePseudoConsole, STARTUPINFOEXW, TerminateProcess,
                UpdateProcThreadAttribute,
            },
        },
    };

    pub struct PtyChild {
        process: HANDLE,
        hpc: HPCON,
        closed: Mutex<bool>,
        /// 进程树 Job Object：close/Drop 时杀整棵子树。
        job: Option<crate::tools::job_object::JobGuard>,
    }

    unsafe impl Send for PtyChild {}
    unsafe impl Sync for PtyChild {}

    fn close_handle(handle: HANDLE) {
        if !handle.is_null() {
            unsafe { CloseHandle(handle) };
        }
    }

    impl PtyChild {
        pub fn spawn(
            command: &str,
            cwd: &std::path::Path,
            input_rx: std::sync::mpsc::Receiver<Vec<u8>>,
            output: OutputQueue,
        ) -> Result<Self, String> {
            let mut in_r: HANDLE = std::ptr::null_mut();
            let mut in_w: HANDLE = std::ptr::null_mut();
            let mut out_r: HANDLE = std::ptr::null_mut();
            let mut out_w: HANDLE = std::ptr::null_mut();
            if unsafe {
                CreatePipe(&mut in_r, &mut in_w, std::ptr::null(), 0) == 0
                    || CreatePipe(&mut out_r, &mut out_w, std::ptr::null(), 0) == 0
            } {
                close_handle(in_r);
                close_handle(in_w);
                close_handle(out_r);
                close_handle(out_w);
                return Err("创建 PTY 管道失败".into());
            }
            let mut hpc: HPCON = 0;
            if unsafe { CreatePseudoConsole(COORD { X: 120, Y: 30 }, in_r, out_w, 0, &mut hpc) }
                != 0
            {
                close_handle(in_r);
                close_handle(in_w);
                close_handle(out_r);
                close_handle(out_w);
                return Err("创建 ConPTY 失败（需 Windows 10 1809+）".into());
            }
            // ConPTY 已接管这两端
            close_handle(in_r);
            close_handle(out_w);

            let mut attr_size: usize = 0;
            unsafe {
                InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size)
            };
            let mut attr_mem = vec![0u64; attr_size / 8 + 1];
            let attr_ptr = attr_mem.as_mut_ptr() as *mut c_void;
            if unsafe { InitializeProcThreadAttributeList(attr_ptr, 1, 0, &mut attr_size) } == 0 {
                unsafe { ClosePseudoConsole(hpc) };
                close_handle(in_w);
                close_handle(out_r);
                return Err("初始化进程属性列表失败".into());
            }
            if unsafe {
                UpdateProcThreadAttribute(
                    attr_ptr,
                    0,
                    ProcThreadAttributePseudoConsole as usize,
                    (&hpc as *const HPCON) as *const c_void,
                    std::mem::size_of::<HPCON>(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            } == 0
            {
                unsafe {
                    DeleteProcThreadAttributeList(attr_ptr);
                    ClosePseudoConsole(hpc);
                }
                close_handle(in_w);
                close_handle(out_r);
                return Err("绑定 ConPTY 到进程属性失败".into());
            }
            let mut startup_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
            startup_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            startup_ex.lpAttributeList = attr_ptr;
            let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
            let mut cmd: Vec<u16> = std::ffi::OsStr::new(command)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let cwd_wide: Vec<u16> = std::ffi::OsStr::new(cwd)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let created = unsafe {
                CreateProcessW(
                    std::ptr::null(),
                    cmd.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT,
                    std::ptr::null(),
                    cwd_wide.as_ptr(),
                    &startup_ex.StartupInfo,
                    &mut pi,
                )
            } != 0;
            unsafe { DeleteProcThreadAttributeList(attr_ptr) };
            if !created {
                unsafe { ClosePseudoConsole(hpc) };
                close_handle(in_w);
                close_handle(out_r);
                return Err("在 ConPTY 中启动命令失败".into());
            }
            close_handle(pi.hThread);

            // Windows 句柄在进程内线程间有效；用 usize 传递以满足 Rust 的 Send 约束。
            let out_r_raw = out_r as usize;
            let in_w_raw = in_w as usize;
            std::thread::spawn(move || {
                let out_r = out_r_raw as HANDLE;
                let mut buf = [0u8; 4096];
                let mut read = 0u32;
                while unsafe {
                    ReadFile(
                        out_r,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    )
                } != 0
                    && read > 0
                {
                    push_output(&output, buf[..read as usize].to_vec());
                }
                close_handle(out_r);
            });
            std::thread::spawn(move || {
                let in_w = in_w_raw as HANDLE;
                let mut written = 0u32;
                while let Ok(chunk) = input_rx.recv() {
                    if unsafe {
                        WriteFile(
                            in_w,
                            chunk.as_ptr(),
                            chunk.len() as u32,
                            &mut written,
                            std::ptr::null_mut(),
                        )
                    } == 0
                    {
                        break;
                    }
                }
                close_handle(in_w);
            });
            let job = crate::tools::job_object::JobGuard::from_handle(pi.hProcess);
            Ok(Self {
                process: pi.hProcess,
                hpc,
                closed: Mutex::new(false),
                job,
            })
        }

        pub fn alive(&self) -> bool {
            let mut code = 0u32;
            unsafe { GetExitCodeProcess(self.process, &mut code) != 0 && code == 259 }
        }

        pub fn close(&self) {
            let mut closed = self.closed.lock().unwrap();
            if *closed {
                return;
            }
            *closed = true;
            if let Some(job) = &self.job {
                job.terminate();
            }
            unsafe {
                TerminateProcess(self.process, 1);
                ClosePseudoConsole(self.hpc);
            }
            close_handle(self.process);
        }
    }

    impl Drop for PtyChild {
        fn drop(&mut self) {
            self.close();
        }
    }
}

// ---------------------------------------------------------------- platform: Unix openpty

#[cfg(unix)]
mod platform {
    use super::*;
    use std::ffi::CString;

    pub struct PtyChild {
        pid: i32,
        master: i32,
        closed: Mutex<bool>,
    }

    impl PtyChild {
        pub fn spawn(
            command: &str,
            cwd: &std::path::Path,
            input_rx: std::sync::mpsc::Receiver<Vec<u8>>,
            output: OutputQueue,
        ) -> Result<Self, String> {
            let mut master = -1;
            let mut slave = -1;
            if unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            } != 0
            {
                return Err("openpty 失败".into());
            }
            let cmd = CString::new(command).map_err(|_| "命令含 NUL 字节".to_string())?;
            let dir = CString::new(cwd.to_string_lossy().as_ref())
                .map_err(|_| "工作目录含 NUL 字节".to_string())?;
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                unsafe {
                    libc::close(master);
                    libc::close(slave);
                }
                return Err("fork 失败".into());
            }
            if pid == 0 {
                unsafe {
                    libc::setsid();
                    libc::ioctl(slave, libc::TIOCSCTTY, 0);
                    libc::chdir(dir.as_ptr());
                    libc::dup2(slave, 0);
                    libc::dup2(slave, 1);
                    libc::dup2(slave, 2);
                    if slave > 2 {
                        libc::close(slave);
                    }
                    libc::close(master);
                    let sh = CString::new("sh").unwrap();
                    let flag = CString::new("-lc").unwrap();
                    libc::execvp(
                        sh.as_ptr(),
                        [sh.as_ptr(), flag.as_ptr(), cmd.as_ptr(), std::ptr::null()].as_ptr(),
                    );
                    libc::_exit(127);
                }
            }
            unsafe { libc::close(slave) };
            let pid_for_reader = pid;
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    let read = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
                    if read <= 0 {
                        break;
                    }
                    push_output(&output, buf[..read as usize].to_vec());
                }
            });
            std::thread::spawn(move || {
                while let Ok(chunk) = input_rx.recv() {
                    let mut sent = 0;
                    while sent < chunk.len() {
                        let written = unsafe {
                            libc::write(master, chunk[sent..].as_ptr().cast(), chunk.len() - sent)
                        };
                        if written <= 0 {
                            return;
                        }
                        sent += written as usize;
                    }
                }
            });
            let _ = pid_for_reader;
            Ok(Self {
                pid,
                master,
                closed: Mutex::new(false),
            })
        }

        pub fn alive(&self) -> bool {
            let mut status = 0i32;
            unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) == 0 }
        }

        pub fn close(&self) {
            let mut closed = self.closed.lock().unwrap();
            if *closed {
                return;
            }
            *closed = true;
            unsafe {
                libc::kill(-self.pid, libc::SIGKILL);
                libc::kill(self.pid, libc::SIGKILL);
                libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                libc::close(self.master);
            }
        }
    }

    impl Drop for PtyChild {
        fn drop(&mut self) {
            self.close();
        }
    }
}

use platform::PtyChild;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shell_tools_reject_unknown_session() {
        let ctx = ToolContext::new(".");
        let args = json!({"session_id": "sh_missing", "text": "hi"});
        let outcome = ShellSendTool.call(&ctx, args).await;
        assert_eq!(outcome.status, crate::registry::ToolStatus::Failed);
        let list = ShellListTool.call(&ctx, json!({})).await;
        assert!(list.is_ok(), "{}", list.output);
    }
}
