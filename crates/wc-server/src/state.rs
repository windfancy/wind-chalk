//! `AppState`：服务端共享状态（§3.2「AppState 装配」）。

use std::path::PathBuf;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use wc_agent::{DeltaBus, RunManager};
use wc_channel::{ChannelBus, ChannelWriter};
use wc_core::config::{AuthMode, ResolvedServer, is_loopback_host};
use wc_store::{Paths, SecretBox, SqliteStore};

/// CSRF token 的派生标签（免得和别的用途共用同一段）。
const CSRF_LABEL: &[u8] = b"wc-csrf-v1";

/// 服务端共享状态。
pub struct AppState {
    /// 生效的服务器配置（host/port/来源）。
    pub server: ResolvedServer,
    /// 生效的鉴权模式。
    pub auth_mode: AuthMode,
    /// 允许的 `Host` 头（小写）。
    pub allowed_hosts: Vec<String>,
    /// 主目录布局。
    pub paths: Paths,
    /// SQLite 仓储。
    pub store: Arc<SqliteStore>,
    /// 通道写句柄（唯一写线程）。
    pub writer: ChannelWriter,
    /// 进程内广播总线（SSE 与游标消费者共用）。
    pub bus: ChannelBus,
    /// 瞬时增量总线（流式 token，不落库）。
    pub deltas: DeltaBus,
    /// 运行登记表（会话互斥 + 取消）。
    pub runs: RunManager,
    /// 主密钥（加解密 API key）。
    pub secrets: SecretBox,
    /// 本地 API token（`keys/api-token`，可选）。
    pub api_token: Option<String>,
    /// CSRF token（由主密钥派生，免登录模式也签发）。
    pub csrf_token: String,
    /// 静态资源目录。
    pub web_dir: PathBuf,
    /// 待审批登记表（M4）。
    pub approvals: Arc<crate::approvals::ApprovalRegistry>,
    /// 会话 → 审批门（会话级授权在同一个门里，随会话结束清除）。
    pub gates: std::sync::Mutex<std::collections::HashMap<String, (String, Arc<wc_tools::Gate>)>>,
    /// 工具调用共享令牌桶限速器（tools.rate_limit_per_minute）。
    pub rate_limiter: Arc<wc_tools::RateLimiter>,
    /// 子代理运行时（并发槽位 + 等待者）。
    pub subagents: Arc<crate::subagents::SubagentRuntime>,
    /// 一次性 setup token（需登录且尚无账户时存在）。
    pub setup_token: Option<String>,
    /// 登录失败限速（M4）。
    pub login_limiter: crate::auth::LoginLimiter,
    /// 待回答提问登记表（§5.5）。
    pub questions: Arc<crate::questions::QuestionRegistry>,
    /// 进程启动时间（Unix 毫秒）。
    pub started_at_ms: u64,
    /// 编译期版本号。
    pub version: &'static str,
    /// 是否信任 `X-Forwarded-Proto`（`config.json` 的 `trusted_proxies` 非空时开启）。
    pub trust_forwarded_proto: bool,
}

impl AppState {
    /// 组装状态（装配顺序由调用方保证：先迁移 DB、再建写线程）。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        server: ResolvedServer,
        paths: Paths,
        store: Arc<SqliteStore>,
        writer: ChannelWriter,
        bus: ChannelBus,
        deltas: DeltaBus,
        secrets: SecretBox,
        csrf_token: String,
    ) -> Self {
        let auth_mode = server.auth_mode;
        let allowed_hosts = wc_core::config::effective_allowed_hosts(&server);
        let web_dir = paths.web_dir.clone();
        let api_token = load_api_token(&paths);
        let setup_token = load_setup_token(&paths);
        let questions = Arc::new(crate::questions::QuestionRegistry::new(store.clone()));
        // `trusted_proxies` 非空者：信任反代的 `X-Forwarded-Proto`（Secure cookie）。
        let trust_forwarded_proto = wc_core::config::BootstrapConfig::from_json(
            &std::fs::read_to_string(&paths.config_file).unwrap_or_default(),
        )
        .map(|config| !config.trusted_proxies.is_empty())
        .unwrap_or(false);
        Self {
            server,
            auth_mode,
            allowed_hosts,
            paths,
            store,
            writer,
            bus,
            deltas,
            runs: RunManager::new(),
            secrets,
            api_token,
            csrf_token,
            web_dir,
            approvals: Arc::new(crate::approvals::ApprovalRegistry::new()),
            gates: std::sync::Mutex::new(std::collections::HashMap::new()),
            rate_limiter: Arc::new(wc_tools::RateLimiter::new()),
            subagents: Arc::new(crate::subagents::SubagentRuntime::new()),
            setup_token,
            login_limiter: crate::auth::LoginLimiter::default(),
            questions,
            started_at_ms: wc_core::clock::now_ms(),
            version: env!("CARGO_PKG_VERSION"),
            trust_forwarded_proto,
        }
    }

    /// 绑定地址是否回环（决定免登录与 `Host` 缺省行为）。
    pub fn bound_to_loopback(&self) -> bool {
        is_loopback_host(&self.server.host)
    }

    /// 是否要求登录：非回环绑定或 `auth = required`（§9.1）。
    pub fn auth_required(&self) -> bool {
        matches!(self.auth_mode, AuthMode::Required) || !self.bound_to_loopback()
    }

    /// 库内 schema 版本（健康检查用）。
    pub async fn schema_version(&self) -> Option<i64> {
        let db = self.store.db().clone();
        db.run(|conn| wc_store::migrations::current_version(conn))
            .await
            .ok()
    }

    /// 运行时长（秒）。
    pub fn uptime_seconds(&self) -> u64 {
        wc_core::clock::now_ms().saturating_sub(self.started_at_ms) / 1000
    }

    /// 校验请求携带的 CSRF token。
    pub fn csrf_matches(&self, candidate: &str) -> bool {
        // 常量时间比较不是必须（token 由主密钥派生且不可爆破），但避免明显的前缀短路。
        candidate.len() == self.csrf_token.len()
            && candidate
                .bytes()
                .zip(self.csrf_token.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }

    /// 校验 `Authorization: Bearer <api-token>`（常量时间比较）。
    pub fn bearer_matches(&self, candidate: &str) -> bool {
        match &self.api_token {
            Some(token) if !token.is_empty() => crate::auth::constant_time_eq(token, candidate),
            _ => false,
        }
    }
}

/// 由 32 字节主密钥派生 CSRF token（换密钥即失效；免登录模式下也签发）。
pub fn derive_csrf_token_from_key(key: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CSRF_LABEL);
    hasher.update(key);
    hex::encode(&hasher.finalize()[..16])
}

fn load_api_token(paths: &Paths) -> Option<String> {
    std::fs::read_to_string(&paths.api_token)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn load_setup_token(paths: &Paths) -> Option<String> {
    std::fs::read_to_string(&paths.setup_token)
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csrf_token_is_stable_for_one_key_and_differs_across_keys() {
        let a = derive_csrf_token_from_key(&[1u8; 32]);
        let b = derive_csrf_token_from_key(&[1u8; 32]);
        let c = derive_csrf_token_from_key(&[2u8; 32]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 32, "16 字节 hex");
        assert!(a.chars().all(|ch| ch.is_ascii_hexdigit()));
    }
}
