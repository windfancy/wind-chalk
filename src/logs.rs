//! `wind-chalk logs`：查看日志尾部，`--follow` 时在 CLI 实时滚动显示新增日志。

use std::io::{Read, Seek, SeekFrom, Write};

use crate::cli::Common;

/// 运行 `logs` 子命令（`--lines N` 默认 100；`--follow` 持续跟踪文件新增内容）。
pub fn run(common: &Common) -> anyhow::Result<()> {
    let paths =
        crate::serve::paths_for(common).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let log_file = crate::logging::log_file_path(&paths.logs_dir);
    let lines = common.lines.unwrap_or(100);

    let content = std::fs::read_to_string(&log_file).unwrap_or_default();
    for line in content
        .lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        println!("{line}");
    }

    if !common.follow {
        if content.is_empty() {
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
