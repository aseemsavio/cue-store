use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

#[derive(Debug, Clone)]
pub enum ApiError {
    Validation(String),
    Unauthenticated(String),
    MissingTenant(String),
    InsufficientScope(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    Superseded(String),
    IdempotencyMismatch(String),
    PayloadTooLarge(String),
    #[allow(dead_code)]
    RateLimited(String),
    IndexingUnavailable(String),
    Internal(String),
}

impl ApiError {
    pub fn validation(msg: impl Into<String>) -> Self {
        ApiError::Validation(msg.into())
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        ApiError::NotFound(msg.into())
    }
    pub fn code(&self) -> &'static str {
        match self {
            ApiError::Validation(_) => "validation_error",
            ApiError::Unauthenticated(_) => "unauthenticated",
            ApiError::MissingTenant(_) => "missing_tenant",
            ApiError::InsufficientScope(_) => "insufficient_scope",
            ApiError::Forbidden(_) => "forbidden",
            ApiError::NotFound(_) => "not_found",
            ApiError::Conflict(_) => "conflict",
            ApiError::Superseded(_) => "superseded",
            ApiError::IdempotencyMismatch(_) => "idempotency_mismatch",
            ApiError::PayloadTooLarge(_) => "payload_too_large",
            ApiError::RateLimited(_) => "rate_limited",
            ApiError::IndexingUnavailable(_) => "indexing_unavailable",
            ApiError::Internal(_) => "internal_error",
        }
    }
    pub fn status(&self) -> StatusCode {
        match self {
            ApiError::Validation(_) => StatusCode::BAD_REQUEST,
            ApiError::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
            ApiError::MissingTenant(_)
            | ApiError::InsufficientScope(_)
            | ApiError::Forbidden(_) => StatusCode::FORBIDDEN,
            ApiError::NotFound(_) => StatusCode::NOT_FOUND,
            ApiError::Conflict(_) | ApiError::Superseded(_) | ApiError::IdempotencyMismatch(_) => {
                StatusCode::CONFLICT
            }
            ApiError::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
            ApiError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            ApiError::IndexingUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            ApiError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
    /// Public description. 5xx details are never leaked.
    pub fn description(&self) -> String {
        match self {
            ApiError::Validation(m)
            | ApiError::Unauthenticated(m)
            | ApiError::MissingTenant(m)
            | ApiError::InsufficientScope(m)
            | ApiError::Forbidden(m)
            | ApiError::NotFound(m)
            | ApiError::Conflict(m)
            | ApiError::Superseded(m)
            | ApiError::IdempotencyMismatch(m)
            | ApiError::PayloadTooLarge(m)
            | ApiError::RateLimited(m)
            | ApiError::IndexingUnavailable(m) => m.clone(),
            ApiError::Internal(_) => "internal error".to_string(),
        }
    }
    pub fn body(&self) -> serde_json::Value {
        json!({"error": self.code(), "error_description": self.description()})
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "database error");
        ApiError::Internal("database error".into())
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code(), self.description())
    }
}

impl std::error::Error for ApiError {}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let ApiError::Internal(detail) = &self {
            tracing::error!(detail = %detail, "internal error");
        } else if self.status().is_server_error() {
            tracing::error!(code = self.code(), detail = %self.description(), "server error");
        }
        let status = self.status();
        let mut resp = (status, Json(self.body())).into_response();
        if status == StatusCode::UNAUTHORIZED {
            resp.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"cue-store\""),
            );
        }
        resp
    }
}
