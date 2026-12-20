//! 日志初始化：stderr + 追加写入 `logs/wind-chalk.log`。
//!
//! 写入文件的每个字节都先经过 [`wc_core::redact::scrub_secrets`]，作为
//! 「日志无密钥」的第一道闸（第二道闸是调用点不要拼密钥）。
//!
//! M0 用单文件追加；每日滚动 + 保留策略（7 天 / 20 MiB）在 M6 的清理任务里落地。

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// 本地时间戳（`YYYY-MM-DD HH:MM:SS.mmm`）：日志在终端与文件里都带上可读时间。
/// 无法获取本地时区时回退 UTC。
#[derive(Clone, Copy)]
struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, writer: &mut Writer<'_>) -> std::fmt::Result {
        let now =
            time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let text = now
            .format(time::macros::format_description!(
                "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]"
            ))
            .unwrap_or_default();
        write!(writer, "{text}")
    }
}

/// 初始化全局日志。可重复调用（第二次为空操作）。
pub fn init(log_file: Option<&Path>, level: &str) {
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(level))
        .unwrap_or_else(|_| EnvFilter::new("info"));

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_target(false)
        .with_timer(LocalTimer)
        .with_ansi(true);

    match log_file.and_then(open_log_file) {
        Some(file) => {
            let writer = ScrubbingWriter {
                file: Arc::new(Mutex::new(file)),
            };
            let file_layer = tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_target(false)
                .with_timer(LocalTimer)
                .with_ansi(false);
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(stderr_layer)
                .with(file_layer)
                .try_init();
        }
        None => {
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(stderr_layer)
                .try_init();
        }
    }
}

/// 日志文件路径（`<home>/logs/wind-chalk.log`）。
pub fn log_file_path(logs_dir: &Path) -> PathBuf {
    logs_dir.join("wind-chalk.log")
}

fn open_log_file(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        eprintln!("警告: 无法创建日志目录 {}: {error}", parent.display());
        return None;
    }
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => Some(file),
        Err(error) => {
            eprintln!("警告: 无法打开日志文件 {}: {error}", path.display());
            None
        }
    }
}

/// 写入前统一脱敏的 writer。
#[derive(Clone)]
struct ScrubbingWriter {
    file: Arc<Mutex<File>>,
}

struct ScrubbingGuard {
    file: Arc<Mutex<File>>,
}

impl<'a> MakeWriter<'a> for ScrubbingWriter {
    type Writer = ScrubbingGuard;

    fn make_writer(&'a self) -> Self::Writer {
        ScrubbingGuard {
            file: self.file.clone(),
        }
    }
}

impl io::Write for ScrubbingGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let scrubbed = wc_core::redact::scrub_secrets(&text);
        let mut guard = self
            .file
            .lock()
            .map_err(|_| io::Error::other("日志文件锁中毒"))?;
        guard.write_all(scrubbed.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self
            .file
            .lock()
            .map_err(|_| io::Error::other("日志文件锁中毒"))?;
        guard.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn scrubbing_writer_hides_secrets_in_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_file_path(dir.path());
        let file = open_log_file(&path).expect("log file opens");
        let writer = ScrubbingWriter {
            file: Arc::new(Mutex::new(file)),
        };
        let mut guard = writer.make_writer();
        guard
            .write_all(b"level=INFO msg=\"key: api_key=sk-secret-1234\"\n")
            .unwrap();
        guard.flush().unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("sk-secret-1234"), "{content}");
        assert!(content.contains("level=INFO"), "{content}");
    }

    #[test]
    fn log_file_path_is_inside_logs_dir() {
        let path = log_file_path(Path::new("/home/tester/.wind-chalk/logs"));
        assert_eq!(
            path,
            PathBuf::from("/home/tester/.wind-chalk/logs/wind-chalk.log")
        );
    }
}
