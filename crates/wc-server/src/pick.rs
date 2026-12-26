//! 调用操作系统原生文件 / 目录选择对话框（本地单用户服务辅助）。
//!
//! 优先在服务端所在机器上弹出系统对话框（Windows: WinForms 对话框；macOS: osascript；
//! Linux: zenity / kdialog），拿不到对话框时返回错误，前端再回退到页内目录浏览器。

use std::process::Stdio;

/// 对话框类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickKind {
    Dir,
    File,
    Save,
}

impl PickKind {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "dir" | "directory" | "folder" => Some(Self::Dir),
            "file" | "open" => Some(Self::File),
            "save" => Some(Self::Save),
            _ => None,
        }
    }

    fn default_title(self) -> &'static str {
        match self {
            Self::Dir => "选择目录",
            Self::File => "选择文件",
            Self::Save => "选择保存位置",
        }
    }
}

/// 弹出系统对话框。`Ok(Some(path))` = 选中；`Ok(None)` = 用户取消；`Err(message)` = 无法弹出。
pub async fn pick_with_os_dialog(
    kind: PickKind,
    title: Option<&str>,
    default_name: Option<&str>,
) -> Result<Option<String>, String> {
    let title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(kind.default_title());
    let default_name = default_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("wind-chalk.db");

    #[cfg(windows)]
    {
        pick_windows(kind, title, default_name).await
    }
    #[cfg(target_os = "macos")]
    {
        pick_macos(kind, title, default_name).await
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err(
                "当前环境没有图形界面（DISPLAY/WAYLAND_DISPLAY 均未设置），无法弹出系统对话框；请使用页面内的目录选择器或直接输入路径"
                    .to_string(),
            );
        }
        pick_linux(kind, title, default_name).await
    }
}

async fn collect_output(
    mut command: tokio::process::Command,
    timeout_secs: u64,
    label: &str,
) -> Result<(bool, String, String), String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        command.output(),
    )
    .await
    .map_err(|_| format!("{label} 超时未响应（已取消）"))?
    .map_err(|error| format!("无法启动 {label}: {error}"))?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    ))
}

#[cfg(windows)]
fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[cfg(windows)]
fn encode_utf16le_base64(text: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes: Vec<u8> = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(windows)]
fn windows_script(kind: PickKind, title: &str, default_name: &str) -> String {
    let title = ps_quote(title);
    let head = "Add-Type -AssemblyName System.Windows.Forms\n\
$owner = New-Object System.Windows.Forms.Form\n\
$owner.TopMost = $true\n\
$owner.ShowInTaskbar = $false\n\
$owner.WindowState = 'Minimized'\n\
$owner.Show()\n";
    let tail = "$owner.Close()\n";
    let body = match kind {
        PickKind::Dir => format!(
            "$d = New-Object System.Windows.Forms.FolderBrowserDialog\n\
$d.Description = {title}\n\
$d.ShowNewFolderButton = $true\n\
if ($d.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) {{ [Console]::Out.Write($d.SelectedPath) }}\n"
        ),
        PickKind::File => format!(
            "$d = New-Object System.Windows.Forms.OpenFileDialog\n\
$d.Title = {title}\n\
$d.Filter = '可执行文件 (*.exe;*.bat;*.cmd;*.ps1)|*.exe;*.bat;*.cmd;*.ps1|所有文件 (*.*)|*.*'\n\
if ($d.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) {{ [Console]::Out.Write($d.FileName) }}\n"
        ),
        PickKind::Save => {
            let default_name = ps_quote(default_name);
            format!(
                "$d = New-Object System.Windows.Forms.SaveFileDialog\n\
$d.Title = {title}\n\
$d.FileName = {default_name}\n\
$d.Filter = 'SQLite 数据库 (*.db)|*.db|所有文件 (*.*)|*.*'\n\
$d.OverwritePrompt = $true\n\
if ($d.ShowDialog($owner) -eq [System.Windows.Forms.DialogResult]::OK) {{ [Console]::Out.Write($d.FileName) }}\n"
            )
        }
    };
    format!("{head}{body}{tail}")
}

#[cfg(windows)]
async fn pick_windows(
    kind: PickKind,
    title: &str,
    default_name: &str,
) -> Result<Option<String>, String> {
    let script = windows_script(kind, title, default_name);
    let encoded = encode_utf16le_base64(&script);
    let mut command = tokio::process::Command::new("powershell");
    command.args([
        "-NoProfile",
        "-STA",
        "-WindowStyle",
        "Hidden",
        "-EncodedCommand",
        &encoded,
    ]);
    let (_ok, stdout, stderr) = collect_output(command, 180, "系统文件对话框").await?;
    let path = stdout.trim().trim_matches('\u{feff}').trim();
    if path.is_empty() {
        let _ = stderr;
        return Ok(None);
    }
    Ok(Some(path.to_string()))
}

#[cfg(target_os = "macos")]
async fn pick_macos(
    kind: PickKind,
    title: &str,
    default_name: &str,
) -> Result<Option<String>, String> {
    let script = match kind {
        PickKind::Dir => format!("POSIX path of (choose folder with prompt \"{title}\")"),
        PickKind::File => format!("POSIX path of (choose file with prompt \"{title}\")"),
        PickKind::Save => format!(
            "POSIX path of (choose file name with prompt \"{title}\" default name \"{default_name}\")"
        ),
    };
    let mut command = tokio::process::Command::new("osascript");
    command.args(["-e", &script]);
    let (ok, stdout, stderr) = collect_output(command, 180, "系统文件对话框").await?;
    if !ok {
        if stderr.contains("User canceled") || stderr.contains("-128") {
            return Ok(None);
        }
        return Err(format!("osascript 失败: {}", stderr.trim()));
    }
    let path = stdout.trim();
    if path.is_empty() {
        return Ok(None);
    }
    Ok(Some(path.to_string()))
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn pick_linux(
    kind: PickKind,
    title: &str,
    default_name: &str,
) -> Result<Option<String>, String> {
    // 优先 zenity，再 kdialog。
    let mut zenity = tokio::process::Command::new("zenity");
    zenity
        .arg("--file-selection")
        .arg(format!("--title={title}"));
    match kind {
        PickKind::Dir => {
            zenity.arg("--directory");
        }
        PickKind::File => {}
        PickKind::Save => {
            zenity
                .arg("--save")
                .arg(format!("--filename={default_name}"));
        }
    }
    match collect_output(zenity, 180, "zenity").await {
        Ok((ok, stdout, stderr)) => {
            if ok {
                let path = stdout.trim();
                return Ok((!path.is_empty()).then(|| path.to_string()));
            }
            if stderr.contains("canceled") || stderr.trim().is_empty() {
                return Ok(None);
            }
            return Err(format!("zenity 失败: {}", stderr.trim()));
        }
        Err(_) => {}
    }
    let mut kdialog = tokio::process::Command::new("kdialog");
    kdialog.arg("--title").arg(title);
    match kind {
        PickKind::Dir => {
            kdialog.arg("--getexistingdirectory");
        }
        PickKind::File => {
            kdialog.arg("--getopenfilename");
        }
        PickKind::Save => {
            kdialog.arg("--getsavefilename").arg(default_name);
        }
    }
    let (ok, stdout, stderr) = collect_output(kdialog, 180, "kdialog").await?;
    if !ok {
        if stderr.trim().is_empty() {
            return Ok(None);
        }
        return Err(format!(
            "系统文件对话框不可用（zenity/kdialog 均失败）: {}",
            stderr.trim()
        ));
    }
    let path = stdout.trim();
    Ok((!path.is_empty()).then(|| path.to_string()))
}
