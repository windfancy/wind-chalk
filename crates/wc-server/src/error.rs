//! `HttpError`：把领域错误码映射成统一错误信封响应（§7.4）。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use wc_core::ApiError;
use wc_store::StoreError;

/// HTTP 层的错误包装（领域 `ApiError` 的 `IntoResponse` 适配器）。
#[derive(Debug)]
pub struct HttpError(pub ApiError);

impl HttpError {
    /// 用错误码 + 消息构造。
    pub fn new(code: wc_core::ErrorCode, message: impl Into<String>) -> Self {
        Self(ApiError::new(code, message))
    }

    /// 借出内部错误（测试断言用）。
    pub fn inner(&self) -> &ApiError {
        &self.0
    }
}

impl From<ApiError> for HttpError {
    fn from(error: ApiError) -> Self {
        Self(error)
    }
}

impl From<StoreError> for HttpError {
    fn from(error: StoreError) -> Self {
        Self(error.to_api())
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if status.is_server_error() {
            // 5xx 只给 error_id 供日志对查，不泄漏内部细节。
            let error_id = self
                .0
                .error_id
                .clone()
                .unwrap_or_else(|| wc_core::ids::new_id("err"));
            let envelope = ApiError::internal("服务内部错误，请用 request_id 查日志", error_id);
            return (status, Json(envelope.to_envelope())).into_response();
        }
        (status, Json(self.0.to_envelope())).into_response()
    }
}
