//! 模型 Profile 的领域类型与校验（§4.1 / §4.8.1）。
//!
//! 这里只放纯逻辑：不碰密文、不建 HTTP 客户端。密钥只以 `has_key` 的形式出现在
//! 对外类型里（§9.3「API 永不回传明文」）。

use serde::{Deserialize, Serialize};

/// 生效中的 profile 在 `config_kv` 里的键名（M1 的单模型路径 = 当前激活 profile）。
pub const ACTIVE_PROFILE_KEY: &str = "active_profile";

/// 本地 profile 的默认最小有效工作窗口（§4.8.1）。
pub const LOCAL_MIN_CONTEXT_WINDOW: u32 = 32_000;

/// 支持的协议（M1 只实现 OpenAI 兼容；其余在 M2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[serde(rename = "openai")]
    #[default]
    OpenAi,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "google")]
    Google,
    #[serde(rename = "bedrock")]
    Bedrock,
}

impl Protocol {
    /// 稳定字符串形式（入库用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Google => "google",
            Self::Bedrock => "bedrock",
        }
    }

    /// 解析协议名。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "openai" => Some(Self::OpenAi),
            "anthropic" => Some(Self::Anthropic),
            "google" => Some(Self::Google),
            "bedrock" => Some(Self::Bedrock),
            _ => None,
        }
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 前缀缓存能力（§4.1.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    /// 不支持（本地 profile 会被校验收紧）。
    #[default]
    None,
    /// 服务端自动复用前缀（OpenAI / llama.cpp slot cache / vLLM APC）。
    Automatic,
    /// 需要显式断点（Anthropic `cache_control`）。
    Explicit,
}

impl CacheMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Automatic => "automatic",
            Self::Explicit => "explicit",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "automatic" => Some(Self::Automatic),
            "explicit" => Some(Self::Explicit),
            _ => None,
        }
    }
}

/// 协议能力矩阵（`caps_json`）。缺项按保守默认。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caps {
    #[serde(default = "default_true")]
    pub tools: bool,
    #[serde(default)]
    pub parallel_tools: bool,
    #[serde(default)]
    pub json_mode: bool,
    #[serde(default)]
    pub json_schema: bool,
    #[serde(default)]
    pub vision: bool,
    /// `None` = 未知（不校验）；`Some("none")` = 明确不支持 thinking。
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub cache: CacheMode,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            tools: true,
            parallel_tools: false,
            json_mode: false,
            json_schema: false,
            vision: false,
            thinking: None,
            cache: CacheMode::None,
        }
    }
}

impl Caps {
    /// 该能力矩阵是否明确声明「不支持 thinking」。
    pub fn thinking_unsupported(&self) -> bool {
        matches!(self.thinking.as_deref(), Some(text) if text.eq_ignore_ascii_case("none"))
    }
}

fn default_true() -> bool {
    true
}

/// 每个 profile 的超时覆盖（秒）。缺省按「本地 / 云端」给不同默认。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timeouts {
    pub connect_s: u64,
    pub first_byte_s: u64,
    pub total_s: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect_s: 10,
            first_byte_s: 60,
            total_s: 600,
        }
    }
}

impl Timeouts {
    /// 本地端点默认：CPU prefill 可能到分钟级，不能沿用云端超时（§4.8.1 第 6 条）。
    pub fn local_default() -> Self {
        Self {
            connect_s: 5,
            first_byte_s: 120,
            total_s: 300,
        }
    }
}

/// 每 1M token 的计价单价（profile 级覆盖内置目录价）。
///
/// 口径：`input_cache_miss` = 输入未命中缓存，`input_cache_hit` = 输入缓存命中，
/// `cache_write` = 缓存写入，`output` = 输出。任一价格未填时该项按 0 计；
/// `input_cache_miss` 与 `output` 都填了才视为「已定价」，否则走内置目录或显示「未定价」。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    #[serde(default = "default_currency")]
    pub currency: String,
    #[serde(default)]
    pub input_cache_hit: Option<f64>,
    #[serde(default)]
    pub input_cache_miss: Option<f64>,
    #[serde(default)]
    pub cache_write: Option<f64>,
    #[serde(default)]
    pub output: Option<f64>,
}

fn default_currency() -> String {
    "USD".to_string()
}

impl Default for Pricing {
    fn default() -> Self {
        Self {
            currency: default_currency(),
            input_cache_hit: None,
            input_cache_miss: None,
            cache_write: None,
            output: None,
        }
    }
}

impl Pricing {
    /// 是否具备完整计价所需的基础单价。
    pub fn is_priced(&self) -> bool {
        self.input_cache_miss.is_some() && self.output.is_some()
    }

    pub fn validate(&self) -> Vec<FieldProblem> {
        let mut problems = Vec::new();
        if self.currency.trim().is_empty() || self.currency.len() > 8 {
            problems.push(FieldProblem::new("pricing.currency", "币种为 1–8 个字符"));
        }
        for (field, value) in [
            ("pricing.input_cache_hit", self.input_cache_hit),
            ("pricing.input_cache_miss", self.input_cache_miss),
            ("pricing.cache_write", self.cache_write),
            ("pricing.output", self.output),
        ] {
            if let Some(price) = value
                && (!price.is_finite() || price < 0.0)
            {
                problems.push(FieldProblem::new(field, "单价必须为非负有限数"));
            }
        }
        problems
    }
}

/// 模型 Profile（对外表示；不含明文密钥）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: i64,
    pub name: String,
    pub protocol: Protocol,
    #[serde(default)]
    pub preset: Option<String>,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// 派生字段：密文或 env 至少有一个（API 只回这个，不回明文）。
    #[serde(default)]
    pub has_key: bool,
    /// 有效工作窗口（阈值与估算用，§4.8.1）。
    #[serde(default)]
    pub context_window: Option<u32>,
    /// 物理上限（仅校验与 doctor 报告）。
    #[serde(default)]
    pub model_max_context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub thinking: Option<String>,
    /// 协议专属参数（`num_ctx` / `extra_body` 等，原样并入请求体顶层）。
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub timeouts: Option<Timeouts>,
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub caps: Caps,
    /// profile 级计价（每 1M token；`None` = 走内置目录或视为未定价）。
    #[serde(default)]
    pub pricing: Option<Pricing>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl ModelProfile {
    /// 是否本地端点：`base_url` 指向回环，或 `preset` 是本地运行时。
    pub fn is_local(&self) -> bool {
        if let Some(preset) = self.preset.as_deref() {
            let preset = preset.trim().to_ascii_lowercase();
            if matches!(
                preset.as_str(),
                "ollama" | "llama_cpp" | "llama.cpp" | "lmstudio"
            ) {
                return true;
            }
        }
        base_url_host(&self.base_url)
            .map(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"))
            .unwrap_or(false)
    }

    /// 生效超时：显式覆盖 > 本地/云端默认。
    pub fn effective_timeouts(&self) -> Timeouts {
        match self.timeouts {
            Some(timeouts) => timeouts,
            None if self.is_local() => Timeouts::local_default(),
            None => Timeouts::default(),
        }
    }

    /// 生效并发：显式覆盖 > 本地 1 / 云端 4（§4.8.1）。
    pub fn effective_concurrency(&self) -> usize {
        match self.concurrency {
            Some(value) => value.max(1) as usize,
            None if self.is_local() => 1,
            None => 4,
        }
    }
}

/// 字段级校验问题（API 逐字段返回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldProblem {
    pub field: String,
    pub message: String,
}

impl FieldProblem {
    pub fn new(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            message: message.into(),
        }
    }
}

/// 校验一个 profile（保存前调用）。返回空 vec 表示通过。
pub fn validate_profile(profile: &ModelProfile) -> Vec<FieldProblem> {
    validate_profile_with_min_window(profile, LOCAL_MIN_CONTEXT_WINDOW)
}

/// 同上，但本地窗口下限由调用方给（对应设置 executor.local_min_context_window）。
pub fn validate_profile_with_min_window(
    profile: &ModelProfile,
    min_local_context_window: u32,
) -> Vec<FieldProblem> {
    let mut problems = Vec::new();

    if profile.name.trim().is_empty() {
        problems.push(FieldProblem::new("name", "名称不能为空"));
    }
    if !profile.base_url.starts_with("http://") && !profile.base_url.starts_with("https://") {
        problems.push(FieldProblem::new(
            "base_url",
            "base_url 必须以 http:// 或 https:// 开头",
        ));
    }
    if base_url_host(&profile.base_url).is_none() {
        problems.push(FieldProblem::new(
            "base_url",
            "base_url 解析不出主机名（例：http://127.0.0.1:8080/v1）",
        ));
    }
    if profile.model.trim().is_empty() {
        problems.push(FieldProblem::new("model", "model 不能为空"));
    }
    if let (Some(window), Some(max)) = (profile.context_window, profile.model_max_context)
        && window > max
    {
        problems.push(FieldProblem::new(
            "context_window",
            format!("有效工作窗口 {window} 不能大于物理上限 model_max_context {max}"),
        ));
    }
    if let Some(temperature) = profile.temperature
        && !(0.0..=2.0).contains(&temperature)
    {
        problems.push(FieldProblem::new(
            "temperature",
            "temperature 必须在 0..2 之间",
        ));
    }
    if let Some(max_output) = profile.max_output
        && max_output < 256
    {
        problems.push(FieldProblem::new("max_output", "max_output 不能小于 256"));
    }
    if let Some(timeouts) = profile.timeouts {
        if timeouts.connect_s == 0 || timeouts.total_s == 0 {
            problems.push(FieldProblem::new("timeouts", "超时秒数必须大于 0"));
        }
        if timeouts.total_s < timeouts.first_byte_s {
            problems.push(FieldProblem::new(
                "timeouts",
                "total_s 不能小于 first_byte_s",
            ));
        }
    }
    if profile.thinking.is_some() && profile.caps.thinking_unsupported() {
        problems.push(FieldProblem::new(
            "thinking",
            "该 profile 的能力矩阵声明不支持 thinking（caps.thinking=none），请清空 thinking",
        ));
    }
    if let Some(pricing) = &profile.pricing {
        problems.extend(pricing.validate());
    }
    if let Some(params) = profile.params.as_object()
        && let Some(num_ctx) = params.get("num_ctx").and_then(|value| value.as_u64())
        && let Some(max) = profile.model_max_context
        && num_ctx > u64::from(max)
    {
        problems.push(FieldProblem::new(
            "params.num_ctx",
            format!("params.num_ctx={num_ctx} 超过物理上限 model_max_context={max}"),
        ));
    }

    // 本地 profile 的硬性前提（§4.8.1）：窗口必须声明且够大；必须支持前缀缓存。
    if profile.is_local() {
        match profile.context_window {
            None => problems.push(FieldProblem::new(
                "context_window",
                format!(
                    "本地 profile 必须显式声明有效工作窗口（≥ {min_local_context_window}），不能用默认值"
                ),
            )),
            Some(window) if window < min_local_context_window => problems.push(FieldProblem::new(
                "context_window",
                format!(
                    "本地 profile 的有效工作窗口 {window} 小于下限 {min_local_context_window}（窗口小会导致压缩风暴）"
                ),
            )),
            Some(_) => {}
        }
        if profile.caps.cache == CacheMode::None {
            problems.push(FieldProblem::new(
                "caps.cache",
                "本地 profile 必须声明前缀缓存能力（caps.cache = automatic/explicit），否则每轮重付 prefill",
            ));
        }
    }

    problems
}

/// 创建/更新 profile 的输入。`api_key` 是全系统唯一出现明文密钥的地方，只写不读。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInput {
    pub name: String,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub preset: Option<String>,
    pub base_url: String,
    pub model: String,
    /// `None` = 不改已有密钥；`Some("")` = 清除；`Some(v)` = 设为 v。
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub model_max_context: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub timeouts: Option<Timeouts>,
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub caps: Caps,
    #[serde(default)]
    pub pricing: Option<Pricing>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl ProfileInput {
    /// 转为待校验的领域对象（`id=0`、`has_key` 按输入推算）。
    pub fn to_profile(&self) -> ModelProfile {
        let has_key = self.api_key.as_deref().is_some_and(|key| !key.is_empty())
            || self
                .api_key_env
                .as_deref()
                .is_some_and(|env| !env.trim().is_empty());
        ModelProfile {
            id: 0,
            name: self.name.trim().to_string(),
            protocol: self.protocol,
            preset: self.preset.clone(),
            base_url: self.base_url.trim().to_string(),
            model: self.model.trim().to_string(),
            api_key_env: self.api_key_env.clone(),
            has_key,
            context_window: self.context_window,
            model_max_context: self.model_max_context,
            max_output: self.max_output,
            temperature: self.temperature,
            thinking: self.thinking.clone(),
            params: self.params.clone(),
            timeouts: self.timeouts,
            concurrency: self.concurrency,
            caps: self.caps.clone(),
            pricing: self.pricing.clone(),
            enabled: self.enabled,
        }
    }

    /// 输入校验（与 `validate_profile` 同一套规则）。
    pub fn validate(&self) -> Vec<FieldProblem> {
        validate_profile(&self.to_profile())
    }

    /// 输入校验（本地窗口下限可配，对应 `executor.local_min_context_window`）。
    pub fn validate_with_min_window(&self, min_local_context_window: u32) -> Vec<FieldProblem> {
        validate_profile_with_min_window(&self.to_profile(), min_local_context_window)
    }
}

/// 从 `base_url` 里取主机名（小写，不含端口）。零依赖解析。
pub fn base_url_host(base_url: &str) -> Option<String> {
    let rest = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    // 去掉可能的 userinfo。
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(stripped) = authority.strip_prefix('[') {
        let host = stripped.split(']').next()?;
        return Some(format!("[{}]", host.to_ascii_lowercase()));
    }
    let host = authority.split(':').next()?;
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_profile() -> ModelProfile {
        ModelProfile {
            id: 1,
            name: "cloud".into(),
            protocol: Protocol::OpenAi,
            preset: None,
            base_url: "https://api.example.com/v1".into(),
            model: "example-model".into(),
            api_key_env: None,
            has_key: true,
            context_window: Some(128_000),
            model_max_context: Some(128_000),
            max_output: Some(8192),
            temperature: Some(0.2),
            thinking: None,
            params: serde_json::json!({}),
            timeouts: None,
            concurrency: None,
            caps: Caps {
                cache: CacheMode::Automatic,
                ..Caps::default()
            },
            enabled: true,
            pricing: None,
        }
    }

    fn local_profile() -> ModelProfile {
        ModelProfile {
            name: "local".into(),
            preset: Some("llama_cpp".into()),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "qwen3-coder".into(),
            has_key: false,
            model_max_context: Some(131_072),
            context_window: Some(98_304),
            caps: Caps {
                cache: CacheMode::Automatic,
                parallel_tools: false,
                ..Caps::default()
            },
            ..base_profile()
        }
    }

    #[test]
    fn protocol_and_cache_round_trip() {
        for protocol in [
            Protocol::OpenAi,
            Protocol::Anthropic,
            Protocol::Google,
            Protocol::Bedrock,
        ] {
            assert_eq!(Protocol::parse(protocol.as_str()), Some(protocol));
        }
        assert_eq!(Protocol::parse("OpenAI"), Some(Protocol::OpenAi));
        assert_eq!(Protocol::parse("nope"), None);
        for mode in [CacheMode::None, CacheMode::Automatic, CacheMode::Explicit] {
            assert_eq!(CacheMode::parse(mode.as_str()), Some(mode));
        }
    }

    #[test]
    fn cloud_profile_passes_validation() {
        assert!(validate_profile(&base_profile()).is_empty());
    }

    #[test]
    fn local_profile_detection_covers_preset_and_loopback() {
        assert!(local_profile().is_local());
        let by_url = ModelProfile {
            preset: None,
            base_url: "http://localhost:11434/v1".into(),
            ..base_profile()
        };
        assert!(by_url.is_local());
        assert!(!base_profile().is_local());
    }

    #[test]
    fn local_profile_requires_declared_window_and_cache() {
        let mut profile = local_profile();
        profile.context_window = None;
        let problems = validate_profile(&profile);
        assert!(
            problems.iter().any(|p| p.field == "context_window"),
            "{problems:?}"
        );

        let mut profile = local_profile();
        profile.context_window = Some(8_000);
        assert!(
            validate_profile(&profile)
                .iter()
                .any(|p| p.field == "context_window")
        );

        let mut profile = local_profile();
        profile.caps.cache = CacheMode::None;
        let problems = validate_profile(&profile);
        assert!(
            problems.iter().any(|p| p.field == "caps.cache"),
            "{problems:?}"
        );
    }

    #[test]
    fn window_cannot_exceed_physical_max() {
        let mut profile = base_profile();
        profile.context_window = Some(200_000);
        profile.model_max_context = Some(128_000);
        let problems = validate_profile(&profile);
        assert!(
            problems.iter().any(|p| p.field == "context_window"),
            "{problems:?}"
        );
    }

    #[test]
    fn thinking_on_unsupported_profile_is_rejected() {
        let mut profile = base_profile();
        profile.thinking = Some("high".into());
        profile.caps.thinking = Some("none".into());
        let problems = validate_profile(&profile);
        assert!(
            problems.iter().any(|p| p.field == "thinking"),
            "{problems:?}"
        );

        // 能力矩阵未知（None）时不拦。
        profile.caps.thinking = None;
        assert!(validate_profile(&profile).is_empty());
    }

    #[test]
    fn num_ctx_above_physical_max_is_rejected() {
        let mut profile = local_profile();
        profile.params = serde_json::json!({ "num_ctx": 262_144 });
        let problems = validate_profile(&profile);
        assert!(
            problems.iter().any(|p| p.field == "params.num_ctx"),
            "{problems:?}"
        );
    }

    #[test]
    fn timeouts_and_parameters_have_sane_defaults() {
        assert_eq!(base_profile().effective_timeouts(), Timeouts::default());
        assert_eq!(
            local_profile().effective_timeouts(),
            Timeouts::local_default()
        );
        assert_eq!(base_profile().effective_concurrency(), 4);
        assert_eq!(local_profile().effective_concurrency(), 1);

        let mut custom = local_profile();
        custom.timeouts = Some(Timeouts {
            connect_s: 1,
            first_byte_s: 10,
            total_s: 20,
        });
        assert_eq!(custom.effective_timeouts().total_s, 20);

        let mut broken = base_profile();
        broken.timeouts = Some(Timeouts {
            connect_s: 1,
            first_byte_s: 30,
            total_s: 10,
        });
        assert!(
            validate_profile(&broken)
                .iter()
                .any(|p| p.field == "timeouts")
        );
    }

    #[test]
    fn base_url_host_handles_ports_ipv6_and_paths() {
        assert_eq!(
            base_url_host("http://127.0.0.1:8080/v1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            base_url_host("https://Api.Example.com/v1/x").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            base_url_host("http://[::1]:11434/v1").as_deref(),
            Some("[::1]")
        );
        assert_eq!(
            base_url_host("https://user:pw@host.tld/v1").as_deref(),
            Some("host.tld")
        );
        assert_eq!(base_url_host("ftp://host/v1"), None);
        assert_eq!(base_url_host("http://"), None);
    }

    #[test]
    fn api_key_plaintext_never_appears_in_serialized_profile() {
        let json = serde_json::to_string(&base_profile()).unwrap();
        assert!(json.contains("has_key"));
        assert!(!json.contains("api_key\":"));
    }
}
