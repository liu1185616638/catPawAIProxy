//! 统一错误类型
//!
//! 定义代理服务中可能出现的各种错误类型，
//! 并提供到 HTTP 状态码和 JSON 响应的转换。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("请求体解析失败: {0}")]
    BadRequest(String),

    #[error("上游服务错误: {0}")]
    UpstreamError(String),

    #[error("上游服务超时")]
    UpstreamTimeout,

    #[error("上下文长度超出模型限制")]
    ContextLimitExceeded(String),

    #[error("内容安全策略拦截")]
    #[allow(dead_code)]
    ContentFilter(String),

    #[error("工具 API 不可用: {0}")]
    ToolApiUnavailable(String),

    #[error("内部错误: {0}")]
    Internal(String),

    #[error("流式响应中断: {0}")]
    #[allow(dead_code)]
    StreamInterrupted(String),
}

impl ProxyError {
    /// 判断错误是否为上下文长度超限
    pub fn is_context_limit(&self) -> bool {
        match self {
            ProxyError::ContextLimitExceeded(_) => true,
            ProxyError::UpstreamError(msg) => {
                let lower = msg.to_lowercase();
                lower.contains("context length")
                    || lower.contains("context window")
                    || lower.contains("token limit")
                    || lower.contains("tokens exceeded")
                    || lower.contains("input length")
                    || lower.contains("model_context_window_exceeded")
                    || lower.contains("prompt length")
                    || lower.contains("max_input_tokens")
            }
            _ => false,
        }
    }

    /// 判断错误是否为超时
    #[allow(dead_code)]
    pub fn is_timeout(&self) -> bool {
        matches!(self, ProxyError::UpstreamTimeout)
            || matches!(self, ProxyError::UpstreamError(ref msg) if {
                let lower = msg.to_lowercase();
                lower.contains("timeout") || lower.contains("deadline exceeded")
            })
    }
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        let (status, error_type, message) = match &self {
            ProxyError::BadRequest(msg) => {
                (StatusCode::BAD_REQUEST, "invalid_request_error", msg.clone())
            }
            ProxyError::UpstreamError(msg) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "api_error", msg.clone())
            }
            ProxyError::UpstreamTimeout => {
                (StatusCode::GATEWAY_TIMEOUT, "api_error", "上游服务响应超时".to_string())
            }
            ProxyError::ContextLimitExceeded(msg) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("上下文长度超出模型限制: {}", msg),
            ),
            ProxyError::ContentFilter(msg) => (
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("内容安全策略拦截: {}", msg),
            ),
            ProxyError::ToolApiUnavailable(msg) => (
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
                msg.clone(),
            ),
            ProxyError::Internal(msg) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "api_error", msg.clone())
            }
            ProxyError::StreamInterrupted(msg) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "api_error", msg.clone())
            }
        };

        let body = json!({
            "error": {
                "type": error_type,
                "message": message,
            }
        });

        (status, Json(body)).into_response()
    }
}

impl From<reqwest::Error> for ProxyError {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            ProxyError::UpstreamTimeout
        } else {
            ProxyError::UpstreamError(e.to_string())
        }
    }
}

impl From<serde_json::Error> for ProxyError {
    fn from(e: serde_json::Error) -> Self {
        ProxyError::BadRequest(e.to_string())
    }
}

impl From<anyhow::Error> for ProxyError {
    fn from(e: anyhow::Error) -> Self {
        ProxyError::Internal(e.to_string())
    }
}
