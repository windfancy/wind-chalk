//! 主目录布局（§3.1）。
//!
//! `WIND_CHALK_HOME` 可整体覆盖；否则用用户主目录下的 `.wind-chalk`。

use std::path::{Path, PathBuf};

use crate::Result;
use crate::StoreError;

/// 解析后的目录/文件布局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// 主目录（`~/.wind-chalk`）。
    pub home: PathBuf,
    /// 启动引导配置（只读）。
    pub config_file: PathBuf,
    pub keys_dir: PathBuf,
    /// 32 字节主密钥（0600）。
    pub secret_key: PathBuf,
    /// 可选本地 API token（0600）。
    pub api_token: PathBuf,
    /// 非回环绑定时的一次性 setup token（0600）。
    pub setup_token: PathBuf,
    /// 项目目录信任记录。
    pub trust_file: PathBuf,
    pub data_dir: PathBuf,
    /// SQLite 主库（WAL）。
    pub db_file: PathBuf,
    pub evidence_dir: PathBuf,
    pub files_dir: PathBuf,
    pub exports_dir: PathBuf,
    pub locks_dir: PathBuf,
    pub logs_dir: PathBuf,
    /// 锁定文件。
    pub lock_file: PathBuf,
    /// 静态资源目录（`web/`）。
    pub web_dir: PathBuf,
}

impl Paths {
    /// 解析布局。`home_override` > `WIND_CHALK_HOME` > `~/.wind-chalk`。
    ///
    /// `web_dir_override` > `<home>/web` > 编译期工作目录下的 `web/`。
    pub fn resolve(
        home_override: Option<&Path>,
        web_dir_override: Option<&Path>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let home = match home_override {
            Some(path) => path.to_path_buf(),
            None => match env("WIND_CHALK_HOME").filter(|value| !value.trim().is_empty()) {
                Some(value) => PathBuf::from(value.trim()),
                None => default_home(env)?,
            },
        };

        let keys_dir = home.join("keys");
        let data_dir = home.join("data");
        let locks_dir = data_dir.join("locks");
        let web_dir = match web_dir_override {
            Some(path) => path.to_path_buf(),
            None => {
                let candidate = home.join("web");
                if candidate.is_dir() {
                    candidate
                } else {
                    default_web_dir()
                }
            }
        };

        Ok(Self {
            config_file: home.join("config.json"),
            secret_key: keys_dir.join("secret.key"),
            api_token: keys_dir.join("api-token"),
            setup_token: keys_dir.join("setup-token.txt"),
            trust_file: home.join("trust.json"),
            db_file: data_dir.join("wind-chalk.db"),
            evidence_dir: data_dir.join("evidence"),
            files_dir: data_dir.join("files"),
            exports_dir: data_dir.join("exports"),
            lock_file: locks_dir.join("wind-chalk.lock"),
            logs_dir: home.join("logs"),
            keys_dir,
            data_dir,
            locks_dir,
            web_dir,
            home,
        })
    }

    /// 创建所有目录（幂等）。
    pub fn ensure(&self) -> Result<()> {
        for dir in [
            &self.home,
            &self.keys_dir,
            &self.data_dir,
            &self.evidence_dir,
            &self.files_dir,
            &self.exports_dir,
            &self.locks_dir,
            &self.logs_dir,
        ] {
            std::fs::create_dir_all(dir).map_err(|error| {
                StoreError::HomeNotWritable(format!("{}: {error}", dir.display()))
            })?;
        }
        Ok(())
    }

    /// 主目录是否可写（doctor 用）。
    pub fn home_writable(&self) -> bool {
        let probe = self.data_dir.join(".write-probe");
        match std::fs::write(&probe, b"ok") {
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }
}

fn default_home(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf> {
    let base = env("USERPROFILE")
        .or_else(|| env("HOME"))
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            StoreError::HomeNotWritable(
                "无法确定用户主目录（USERPROFILE / HOME 都为空）".to_string(),
            )
        })?;
    Ok(base.join(".wind-chalk"))
}

fn default_web_dir() -> PathBuf {
    // 开发时从仓库根运行：`cargo run` 的当前目录就是仓库根。
    let from_cwd = PathBuf::from("web");
    if from_cwd.is_dir() {
        return from_cwd;
    }
    // 退路：可执行文件同级的 `web/`。
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("web")))
        .unwrap_or(from_cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn env_overrides_default_home() {
        let env = |key: &str| match key {
            "WIND_CHALK_HOME" => Some("/tmp/wc-home".to_string()),
            _ => None,
        };
        let paths = Paths::resolve(None, None, &env).unwrap();
        assert_eq!(paths.home, PathBuf::from("/tmp/wc-home"));
        assert_eq!(
            paths.db_file,
            PathBuf::from("/tmp/wc-home/data/wind-chalk.db")
        );
        assert_eq!(
            paths.secret_key,
            PathBuf::from("/tmp/wc-home/keys/secret.key")
        );
    }

    #[test]
    fn explicit_override_wins_over_env() {
        let env = |key: &str| match key {
            "WIND_CHALK_HOME" => Some("/tmp/from-env".to_string()),
            _ => None,
        };
        let paths = Paths::resolve(Some(Path::new("/tmp/from-arg")), None, &env).unwrap();
        assert_eq!(paths.home, PathBuf::from("/tmp/from-arg"));
    }

    #[test]
    fn falls_back_to_user_home() {
        let env = |key: &str| match key {
            "USERPROFILE" => Some("/home/tester".to_string()),
            _ => None,
        };
        let paths = Paths::resolve(None, None, &env).unwrap();
        assert_eq!(paths.home, PathBuf::from("/home/tester/.wind-chalk"));
    }

    #[test]
    fn missing_home_env_is_reported() {
        let error = Paths::resolve(None, None, &no_env).unwrap_err();
        assert!(matches!(error, StoreError::HomeNotWritable(_)), "{error}");
    }

    #[test]
    fn ensure_creates_every_directory_and_is_writable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), None, &no_env).unwrap();
        paths.ensure().unwrap();
        for probe in [
            &paths.keys_dir,
            &paths.data_dir,
            &paths.evidence_dir,
            &paths.files_dir,
            &paths.exports_dir,
            &paths.locks_dir,
            &paths.logs_dir,
        ] {
            assert!(probe.is_dir(), "缺少目录 {}", probe.display());
        }
        assert!(paths.home_writable());
    }

    #[test]
    fn web_dir_override_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::resolve(Some(dir.path()), Some(Path::new("/srv/web")), &no_env).unwrap();
        assert_eq!(paths.web_dir, PathBuf::from("/srv/web"));
    }
}
