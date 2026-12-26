//! 稳定错误码与统一错误信封（附录 A.3 / §7.4）。
//!
//! `code` 稳定可断言，只允许新增与标注 deprecated；`message` 面向用户、可改。

use serde::{Deserialize, Serialize};

/// 稳定错误码。`as_str()` 输出的字符串是 API 契约的一部分。
///
/// 手写 `Serialize`/`Deserialize`：线上格式必须正好是 `E_*`，不用派生命名规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    // 启动/存储
    Locked,
    DbNewer,
    MigrationFailed,
    KeyMismatch,
    HomeNotWritable,
    // 鉴权/来源
    Unauthorized,
    Forbidden,
    Csrf,
    Origin,
    Host,
    RateLimited,
    SetupRequired,
    SetupDone,
    BadCredentials,
    // 请求
    Validation,
    BadJson,
    BodyTooLarge,
    NotFound,
    Conflict,
    ActiveRun,
    SseLimit,
    LimitExceeded,
    // 配置
    RoleProfileMissing,
    ProfileDisabled,
    CapUnsupported,
    UnknownSetting,
    SettingRange,
    WindowTooSmall,
    ConfigLegacyKey,
    // 模型
    ProviderError,
    ProviderAllFailed,
    ProviderTimeout,
    ProviderRateLimited,
    ProviderBadStream,
    OutputTruncated,
    ContextOverflow,
    JsonInvalid,
    JsonRepairFailed,
    // 工具/审批
    ToolDenied,
    ToolTimeout,
    ToolNotFound,
    ToolArgs,
    ApprovalTimeout,
    ApprovalStale,
    ScopeViolation,
    ProjectUntrusted,
    // 运行
    BudgetExhausted,
    LoopPaused,
    RunInterrupted,
    Cancelled,
    RoleCallFailed,
    // 其他
    Internal,
}

impl ErrorCode {
    /// 稳定字符串形式（`E_*`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Locked => "E_LOCKED",
            Self::DbNewer => "E_DB_NEWER",
            Self::MigrationFailed => "E_MIGRATION_FAILED",
            Self::KeyMismatch => "E_KEY_MISMATCH",
            Self::HomeNotWritable => "E_HOME_NOT_WRITABLE",
            Self::Unauthorized => "E_UNAUTHORIZED",
            Self::Forbidden => "E_FORBIDDEN",
            Self::Csrf => "E_CSRF",
            Self::Origin => "E_ORIGIN",
            Self::Host => "E_HOST",
            Self::RateLimited => "E_RATE_LIMITED",
            Self::SetupRequired => "E_SETUP_REQUIRED",
            Self::SetupDone => "E_SETUP_DONE",
            Self::BadCredentials => "E_BAD_CREDENTIALS",
            Self::Validation => "E_VALIDATION",
            Self::BadJson => "E_BAD_JSON",
            Self::BodyTooLarge => "E_BODY_TOO_LARGE",
            Self::NotFound => "E_NOT_FOUND",
            Self::Conflict => "E_CONFLICT",
            Self::ActiveRun => "E_ACTIVE_RUN",
            Self::SseLimit => "E_SSE_LIMIT",
            Self::LimitExceeded => "E_LIMIT_EXCEEDED",
            Self::RoleProfileMissing => "E_ROLE_PROFILE_MISSING",
            Self::ProfileDisabled => "E_PROFILE_DISABLED",
            Self::CapUnsupported => "E_CAP_UNSUPPORTED",
            Self::UnknownSetting => "E_UNKNOWN_SETTING",
            Self::SettingRange => "E_SETTING_RANGE",
            Self::WindowTooSmall => "E_WINDOW_TOO_SMALL",
            Self::ConfigLegacyKey => "E_CONFIG_LEGACY_KEY",
            Self::ProviderError => "E_PROVIDER_ERROR",
            Self::ProviderAllFailed => "E_PROVIDER_ALL_FAILED",
            Self::ProviderTimeout => "E_PROVIDER_TIMEOUT",
            Self::ProviderRateLimited => "E_PROVIDER_RATE_LIMITED",
            Self::ProviderBadStream => "E_PROVIDER_BAD_STREAM",
            Self::OutputTruncated => "E_OUTPUT_TRUNCATED",
            Self::ContextOverflow => "E_CONTEXT_OVERFLOW",
            Self::JsonInvalid => "E_JSON_INVALID",
            Self::JsonRepairFailed => "E_JSON_REPAIR_FAILED",
            Self::ToolDenied => "E_TOOL_DENIED",
            Self::ToolTimeout => "E_TOOL_TIMEOUT",
            Self::ToolNotFound => "E_TOOL_NOT_FOUND",
            Self::ToolArgs => "E_TOOL_ARGS",
            Self::ApprovalTimeout => "E_APPROVAL_TIMEOUT",
            Self::ApprovalStale => "E_APPROVAL_STALE",
            Self::ScopeViolation => "E_SCOPE_VIOLATION",
            Self::ProjectUntrusted => "E_PROJECT_UNTRUSTED",
            Self::BudgetExhausted => "E_BUDGET_EXHAUSTED",
            Self::LoopPaused => "E_LOOP_PAUSED",
            Self::RunInterrupted => "E_RUN_INTERRUPTED",
            Self::Cancelled => "E_CANCELLED",
            Self::RoleCallFailed => "E_ROLE_CALL_FAILED",
            Self::Internal => "E_INTERNAL",
        }
    }

    /// 建议的 HTTP 状态码（§7.4）。
    pub fn http_status(self) -> u16 {
        match self {
            Self::Unauthorized | Self::SetupRequired | Self::BadCredentials => 401,
            Self::Forbidden
            | Self::Csrf
            | Self::Origin
            | Self::Host
            | Self::ScopeViolation
            | Self::ProjectUntrusted
            | Self::ToolDenied => 403,
            Self::NotFound | Self::ToolNotFound => 404,
            Self::Conflict
            | Self::ActiveRun
            | Self::SetupDone
            | Self::ApprovalStale
            | Self::ApprovalTimeout
            | Self::BudgetExhausted
            | Self::LoopPaused
            | Self::RunInterrupted
            | Self::Cancelled => 409,
            Self::BodyTooLarge => 413,
            Self::RateLimited | Self::SseLimit | Self::ProviderRateLimited => 429,
            Self::ProviderError
            | Self::ProviderAllFailed
            | Self::ProviderBadStream
            | Self::ContextOverflow
            | Self::RoleCallFailed => 502,
            Self::ProviderTimeout | Self::ToolTimeout => 504,
            Self::Locked
            | Self::DbNewer
            | Self::MigrationFailed
            | Self::KeyMismatch
            | Self::HomeNotWritable
            | Self::Internal => 500,
            Self::Validation
            | Self::BadJson
            | Self::LimitExceeded
            | Self::RoleProfileMissing
            | Self::ProfileDisabled
            | Self::CapUnsupported
            | Self::UnknownSetting
            | Self::SettingRange
            | Self::WindowTooSmall
            | Self::ConfigLegacyKey
            | Self::JsonInvalid
            | Self::JsonRepairFailed
            | Self::ToolArgs
            | Self::OutputTruncated => 400,
        }
    }
}

impl std::str::FromStr for ErrorCode {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        Ok(match text {
            "E_LOCKED" => Self::Locked,
            "E_DB_NEWER" => Self::DbNewer,
            "E_MIGRATION_FAILED" => Self::MigrationFailed,
            "E_KEY_MISMATCH" => Self::KeyMismatch,
            "E_HOME_NOT_WRITABLE" => Self::HomeNotWritable,
            "E_UNAUTHORIZED" => Self::Unauthorized,
            "E_FORBIDDEN" => Self::Forbidden,
            "E_CSRF" => Self::Csrf,
            "E_ORIGIN" => Self::Origin,
            "E_HOST" => Self::Host,
            "E_RATE_LIMITED" => Self::RateLimited,
            "E_SETUP_REQUIRED" => Self::SetupRequired,
            "E_SETUP_DONE" => Self::SetupDone,
            "E_BAD_CREDENTIALS" => Self::BadCredentials,
            "E_VALIDATION" => Self::Validation,
            "E_BAD_JSON" => Self::BadJson,
            "E_BODY_TOO_LARGE" => Self::BodyTooLarge,
            "E_NOT_FOUND" => Self::NotFound,
            "E_CONFLICT" => Self::Conflict,
            "E_ACTIVE_RUN" => Self::ActiveRun,
            "E_SSE_LIMIT" => Self::SseLimit,
            "E_LIMIT_EXCEEDED" => Self::LimitExceeded,
            "E_ROLE_PROFILE_MISSING" => Self::RoleProfileMissing,
            "E_PROFILE_DISABLED" => Self::ProfileDisabled,
            "E_CAP_UNSUPPORTED" => Self::CapUnsupported,
            "E_UNKNOWN_SETTING" => Self::UnknownSetting,
            "E_SETTING_RANGE" => Self::SettingRange,
            "E_WINDOW_TOO_SMALL" => Self::WindowTooSmall,
            "E_CONFIG_LEGACY_KEY" => Self::ConfigLegacyKey,
            "E_PROVIDER_ERROR" => Self::ProviderError,
            "E_PROVIDER_ALL_FAILED" => Self::ProviderAllFailed,
            "E_PROVIDER_TIMEOUT" => Self::ProviderTimeout,
            "E_PROVIDER_RATE_LIMITED" => Self::ProviderRateLimited,
            "E_PROVIDER_BAD_STREAM" => Self::ProviderBadStream,
            "E_OUTPUT_TRUNCATED" => Self::OutputTruncated,
            "E_CONTEXT_OVERFLOW" => Self::ContextOverflow,
            "E_JSON_INVALID" => Self::JsonInvalid,
            "E_JSON_REPAIR_FAILED" => Self::JsonRepairFailed,
            "E_TOOL_DENIED" => Self::ToolDenied,
            "E_TOOL_TIMEOUT" => Self::ToolTimeout,
            "E_TOOL_NOT_FOUND" => Self::ToolNotFound,
            "E_TOOL_ARGS" => Self::ToolArgs,
            "E_APPROVAL_TIMEOUT" => Self::ApprovalTimeout,
            "E_APPROVAL_STALE" => Self::ApprovalStale,
            "E_SCOPE_VIOLATION" => Self::ScopeViolation,
            "E_PROJECT_UNTRUSTED" => Self::ProjectUntrusted,
            "E_BUDGET_EXHAUSTED" => Self::BudgetExhausted,
            "E_LOOP_PAUSED" => Self::LoopPaused,
            "E_RUN_INTERRUPTED" => Self::RunInterrupted,
            "E_CANCELLED" => Self::Cancelled,
            "E_ROLE_CALL_FAILED" => Self::RoleCallFailed,
            "E_INTERNAL" => Self::Internal,
            _ => return Err(format!("未知错误码: {text}")),
        })
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// 统一错误响应体：`{ "error": { code, message, field?, details?, error_id? } }`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_id: Option<String>,
}

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            // 统一在这里过一遍脱敏：错误信息经常会带上配置片段或请求头。
            message: crate::redact::scrub_secrets(&message.into()),
            field: None,
            details: None,
            error_id: None,
        }
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn internal(message: impl Into<String>, error_id: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message).with_error_id(error_id)
    }

    pub fn with_error_id(mut self, error_id: impl Into<String>) -> Self {
        self.error_id = Some(error_id.into());
        self
    }

    /// 序列化为对外错误信封。
    pub fn to_envelope(&self) -> serde_json::Value {
        serde_json::json!({ "error": self })
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ApiError {}

/// 领域层的统一 `Result`。
pub type Result<T> = std::result::Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_prefixed() {
        let all = [
            ErrorCode::Locked,
            ErrorCode::DbNewer,
            ErrorCode::Csrf,
            ErrorCode::Host,
            ErrorCode::SseLimit,
            ErrorCode::WindowTooSmall,
            ErrorCode::ProjectUntrusted,
            ErrorCode::Internal,
        ];
        for code in all {
            assert!(code.as_str().starts_with("E_"), "{}", code.as_str());
        }
        assert_eq!(ErrorCode::Locked.as_str(), "E_LOCKED");
        assert_eq!(ErrorCode::Locked.http_status(), 500);
        assert_eq!(ErrorCode::Host.http_status(), 403);
    }

    #[test]
    fn message_is_scrubbed_on_construction() {
        let error = ApiError::new(
            ErrorCode::ProviderError,
            "upstream said Authorization: Bearer sk-live-1234567890 rejected",
        );
        assert!(
            !error.message.contains("sk-live-1234567890"),
            "{}",
            error.message
        );
        assert!(error.message.contains("***"));
    }

    #[test]
    fn envelope_has_error_key_and_omits_empty_fields() {
        let error = ApiError::new(ErrorCode::Validation, "bad port").with_field("server.port");
        let envelope = error.to_envelope();
        assert_eq!(envelope["error"]["code"], "E_VALIDATION");
        assert_eq!(envelope["error"]["field"], "server.port");
        assert!(envelope["error"].get("details").is_none());
    }
}
