//! 作用域与路径解析（§5.3）：文件工具限制在 `workdir` + `allow_dirs` 内，
//! 拒绝越界、绝对路径逃逸与符号链接逃逸。

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::env::ToolEnv;

/// 工具调用上下文。
#[derive(Clone)]
pub struct ToolContext {
    /// 会话工作目录（文件工具的默认真实边界）。
    pub workdir: PathBuf,
    /// 额外允许的目录。
    pub allow_dirs: Vec<PathBuf>,
    /// 单次工具调用墙钟上限。
    pub timeout: Duration,
    /// 取消令牌（运行取消 / 超时）。
    pub cancel: CancellationToken,
    /// 服务层注入的数据/治理能力（单测可注入内存实现）。
    pub env: Option<Arc<dyn ToolEnv>>,
    /// 会话产物输出目录（工作空间内 `sessions/<session_id>/`）；`write` 相对路径默认落这里。
    pub output_dir: Option<std::path::PathBuf>,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("workdir", &self.workdir)
            .field("allow_dirs", &self.allow_dirs)
            .field("timeout", &self.timeout)
            .field("cancel", &self.cancel)
            .field("has_env", &self.env.is_some())
            .finish()
    }
}

impl ToolContext {
    /// 新建上下文（`workdir` 会被规范化）。
    pub fn new(workdir: impl AsRef<Path>) -> Self {
        Self {
            workdir: workdir.as_ref().to_path_buf(),
            allow_dirs: Vec::new(),
            timeout: Duration::from_secs(120),
            cancel: CancellationToken::new(),
            env: None,
            output_dir: None,
        }
    }

    pub fn with_allow_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.allow_dirs = dirs;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_env(mut self, env: Arc<dyn ToolEnv>) -> Self {
        self.env = Some(env);
        self
    }

    pub fn with_output_dir(mut self, output_dir: Option<std::path::PathBuf>) -> Self {
        self.output_dir = output_dir;
        self
    }

    pub fn with_env_opt(mut self, env: Option<Arc<dyn ToolEnv>>) -> Self {
        self.env = env;
        self
    }
}

/// 作用域错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopeError {
    /// 路径超出允许目录。
    #[error("路径越界: {0}（只允许 workdir 与 allow_dirs 之内）")]
    Outside(String),
    /// 路径无法解析（空、含 NUL）。
    #[error("非法路径: {0}")]
    Invalid(String),
}

/// 把用户/模型给的路径解析成绝对路径并确认在允许范围内。
///
/// 规则：
/// 1. 相对路径相对 `workdir`；
/// 2. 词法规范化 `.` / `..`（不碰磁盘）；
/// 3. 若路径存在（或其最近存在的祖先存在），用 `canonicalize` 展开符号链接后再比较，
///    从而拒绝「软链接指向界外」这一逃逸方式。
pub fn resolve_in_scope(ctx: &ToolContext, requested: &str) -> Result<PathBuf, ScopeError> {
    if requested.trim().is_empty() || requested.contains('\0') {
        return Err(ScopeError::Invalid(requested.to_string()));
    }
    let raw = Path::new(requested);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        ctx.workdir.join(raw)
    };
    let lexical = lexical_normalize(&joined);
    // 先把路径里存在的部分展开（符号链接 + Windows `\\?\` 长路径前缀），再与同样
    // 规范化过的根比较；否则合法路径会因为前缀不一致而被当成越界。
    let candidate = canonicalize_existing_prefix(&lexical).unwrap_or(lexical);
    let roots = roots_of(ctx);
    if roots.iter().any(|root| candidate.starts_with(root)) {
        Ok(candidate)
    } else {
        Err(ScopeError::Outside(requested.to_string()))
    }
}

/// 允许的根目录（已做存在部分规范化）。
fn roots_of(ctx: &ToolContext) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for dir in std::iter::once(&ctx.workdir).chain(ctx.allow_dirs.iter()) {
        let normalized =
            canonicalize_existing_prefix(dir).unwrap_or_else(|| lexical_normalize(dir));
        if !roots.contains(&normalized) {
            roots.push(normalized);
        }
    }
    if roots.is_empty() {
        roots.push(lexical_normalize(&ctx.workdir));
    }
    roots
}

/// 词法规范化：处理 `.` 与 `..`，不访问文件系统。
pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 把路径里存在的部分展开符号链接；整条路径都不存在时返回 `None`。
pub fn canonicalize_existing_prefix(path: &Path) -> Option<PathBuf> {
    // 先尝试整条路径。
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    // 否则向上找第一个存在的祖先，展开后再把剩余部分接回去。
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path.to_path_buf();
    loop {
        let parent = cursor.parent().map(Path::to_path_buf)?;
        let name = cursor.file_name().map(|name| name.to_os_string())?;
        suffix.push(name);
        cursor = parent;
        if let Ok(canonical) = std::fs::canonicalize(&cursor) {
            let mut out = canonical;
            for part in suffix.into_iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        cursor.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ctx() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(canonical.join("sub")).unwrap();
        std::fs::write(canonical.join("a.txt"), "hello").unwrap();
        std::fs::write(canonical.join("sub").join("b.txt"), "world").unwrap();
        let ctx = ToolContext::new(&canonical);
        (dir, ctx)
    }

    #[test]
    fn relative_paths_resolve_inside_workdir() {
        let (_dir, ctx) = temp_ctx();
        let resolved = resolve_in_scope(&ctx, "a.txt").unwrap();
        assert!(resolved.ends_with("a.txt"));
        assert!(resolved.starts_with(std::fs::canonicalize(&ctx.workdir).unwrap()));

        let nested = resolve_in_scope(&ctx, "sub/b.txt").unwrap();
        assert!(nested.ends_with("b.txt"));
    }

    #[test]
    fn parent_traversal_is_rejected() {
        let (_dir, ctx) = temp_ctx();
        let error = resolve_in_scope(&ctx, "../secret.txt").unwrap_err();
        assert!(matches!(error, ScopeError::Outside(_)), "{error}");
        assert!(matches!(
            resolve_in_scope(&ctx, "sub/../../outside").unwrap_err(),
            ScopeError::Outside(_)
        ));
    }

    #[test]
    fn absolute_paths_outside_scope_are_rejected() {
        let (_dir, ctx) = temp_ctx();
        let outside = if cfg!(windows) {
            "C:\\Windows\\win.ini"
        } else {
            "/etc/passwd"
        };
        assert!(matches!(
            resolve_in_scope(&ctx, outside).unwrap_err(),
            ScopeError::Outside(_)
        ));
    }

    #[test]
    fn empty_and_nul_paths_are_invalid() {
        let (_dir, ctx) = temp_ctx();
        assert!(matches!(
            resolve_in_scope(&ctx, "  ").unwrap_err(),
            ScopeError::Invalid(_)
        ));
        assert!(matches!(
            resolve_in_scope(&ctx, "a\0b").unwrap_err(),
            ScopeError::Invalid(_)
        ));
    }

    #[test]
    fn allow_dirs_extends_but_does_not_widen_beyond() {
        let (dir, base_ctx) = temp_ctx();
        let extra = dir.path().join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(extra.join("c.txt"), "c").unwrap();
        let ctx = base_ctx.with_allow_dirs(vec![extra.clone()]);

        let resolved = resolve_in_scope(&ctx, extra.join("c.txt").to_str().unwrap()).unwrap();
        assert!(resolved.ends_with("c.txt"));

        // 仍然不能逃到两级之外
        assert!(resolve_in_scope(&ctx, "../outside.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        let (dir, ctx) = temp_ctx();
        let outside = dir.path().parent().unwrap().join("wc-outside-target.txt");
        std::fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, ctx.workdir.join("link.txt")).unwrap();

        let error = resolve_in_scope(&ctx, "link.txt").unwrap_err();
        assert!(matches!(error, ScopeError::Outside(_)), "{error}");
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn lexical_normalize_handles_dots() {
        assert_eq!(
            lexical_normalize(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
    }

    #[test]
    fn context_defaults_are_conservative() {
        let ctx = ToolContext::new(".");
        assert_eq!(ctx.timeout, Duration::from_secs(120));
        assert!(ctx.allow_dirs.is_empty());
        assert!(!ctx.cancel.is_cancelled());
    }
}
