//! `wind-chalk logs`：查看日志尾部，`--follow` 时在 CLI 实时滚动显示新增日志。

use std::io::{Read, Seek, SeekFrom, Write};

use crate::cli::Common;

/// 从文件尾部反向分块读取最后 `want` 行（最多读 2 MiB）。
fn read_tail_lines(path: &std::path::Path, want: usize) -> Vec<String> {
    const CHUNK: usize = 64 * 1024;
    const MAX_READ: usize = 2 * 1024 * 1024;
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return Vec::new();
    };
    if len == 0 {
        return Vec::new();
    }
    let mut pos = len;
    let mut buf: Vec<u8> = Vec::new();
    while pos > 0 && buf.len() < MAX_READ {
        let take = (pos as usize).min(CHUNK);
        pos -= take as u64;
        if file.seek(SeekFrom::Start(pos)).is_err() {
            break;
        }
        let mut chunk = vec![0u8; take];
        if file.read_exact(&mut chunk).is_err() {
            break;
        }
        chunk.extend_from_slice(&buf);
        buf = chunk;
        let newline_count = buf.iter().filter(|&&byte| byte == b'\n').count();
        if newline_count >= want.saturating_add(1) {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if lines.last().is_some_and(|line| line.is_empty()) && buf.ends_with(b"\n") {
        lines.pop();
    }
    let start = lines.len().saturating_sub(want);
    lines[start..].iter().map(|line| line.to_string()).collect()
}

/// 运行 `logs` 子命令（`--lines N` 默认 100；`--follow` 持续跟踪文件新增内容）。
pub fn run(common: &Common) -> anyhow::Result<()> {
    let paths =
        crate::serve::paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let log_file = crate::logging::log_file_path(&paths.logs_dir);
    let lines = common.lines.unwrap_or(100);

    let tail = read_tail_lines(&log_file, lines);
    for line in &tail {
        println!("{line}");
    }

    if !common.follow {
        if tail.is_empty() {
            eprintln!("（日志为空：{}）", log_file.display());
        }
        return Ok(());
    }

    let mut pos = std::fs::metadata(&log_file)
        .map(|meta| meta.len())
        .unwrap_or(0);
    eprintln!("（正在滚动显示日志 {}，Ctrl+C 退出）", log_file.display());
    loop {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let Ok(meta) = std::fs::metadata(&log_file) else {
            continue;
        };
        if meta.len() < pos {
            pos = 0;
        }
        if meta.len() > pos
            && let Ok(mut file) = std::fs::File::open(&log_file)
            && file.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut buf = String::new();
            if file.read_to_string(&mut buf).is_ok() {
                print!("{buf}");
                let _ = std::io::stdout().flush();
                pos = meta.len();
            }
        }
    }
}
