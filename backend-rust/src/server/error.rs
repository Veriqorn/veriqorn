//! The error every handler returns. The HTTP pipeline turns it into the
//! public error envelope.

use super::http::error_response;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use deadpool_postgres::PoolError;
use serde_json::Value;
use std::{borrow::Cow, error::Error as _, fmt};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: Cow<'static, str>,
    pub details: Option<Value>,
    /// Present in the response and, for server errors, in the log.
    pub correlation_id: Uuid,
}

impl HttpError {
    pub fn new(
        status: StatusCode,
        code: &'static str,
        message: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
            correlation_id: Uuid::new_v4(),
        }
    }

    pub fn bad_request(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub fn unauthorized(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, message)
    }

    pub fn forbidden(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn not_found(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }

    pub fn conflict(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn route_not_found() -> Self {
        Self::not_found("NOT_FOUND", "Route not found")
    }

    /// Logs the cause and hides it from the client.
    pub fn internal(cause: impl fmt::Display) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Internal server error",
        )
        .logged(cause)
    }

    fn database_unavailable(cause: impl fmt::Display) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "DATABASE_UNAVAILABLE",
            "Database is temporarily unavailable",
        )
        .logged(cause)
    }

    fn logged(self, cause: impl fmt::Display) -> Self {
        eprintln!("[{}] {}: {cause}", self.correlation_id, self.code);
        self
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} {}", self.code, self.message)
    }
}

impl std::error::Error for HttpError {}

impl From<tokio_postgres::Error> for HttpError {
    fn from(error: tokio_postgres::Error) -> Self {
        // The detail field of a database error can carry row values, so the log
        // gets only the state and the message.
        match error.as_db_error() {
            Some(cause) => Self::internal(format!("{} {}", cause.code().code(), cause.message())),
            None if error.is_closed()
                || error.source().is_some_and(|s| s.is::<std::io::Error>()) =>
            {
                Self::database_unavailable(&error)
            }
            None => Self::internal(match error.source() {
                Some(source) => format!("{error}: {source}"),
                None => error.to_string(),
            }),
        }
    }
}

impl From<PoolError> for HttpError {
    fn from(error: PoolError) -> Self {
        Self::database_unavailable(error)
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        error_response(self)
    }
}
