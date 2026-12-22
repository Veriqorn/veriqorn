use crate::server::error::HttpError;
use axum::{
    body::Bytes,
    extract::{FromRequest, Request},
    http::StatusCode,
};
use serde_json::Value;

/// A JSON body. Like Bun, it does not require a `Content-Type`.
///
/// Put it last in the handler arguments: extractors run in order, so the body
/// is read only after authentication and access checks.
pub struct JsonBody(pub Value);

impl<S: Send + Sync> FromRequest<S> for JsonBody {
    type Rejection = HttpError;

    async fn from_request(request: Request, state: &S) -> Result<Self, HttpError> {
        parse(&read_bytes(request, state).await?).map(Self)
    }
}

impl JsonBody {
    /// Allows a truly empty body while still rejecting invalid JSON.
    pub async fn optional<S: Send + Sync>(
        request: Request,
        state: &S,
    ) -> Result<Option<Value>, HttpError> {
        let bytes = read_bytes(request, state).await?;
        (!bytes.is_empty()).then(|| parse(&bytes)).transpose()
    }
}

fn parse(bytes: &[u8]) -> Result<Value, HttpError> {
    serde_json::from_slice(bytes)
        .map_err(|_| HttpError::bad_request("INVALID_JSON", "Request body must be valid JSON"))
}

async fn read_bytes<S: Send + Sync>(request: Request, state: &S) -> Result<Bytes, HttpError> {
    Bytes::from_request(request, state)
        .await
        .map_err(|rejection| match rejection.status() {
            status @ StatusCode::PAYLOAD_TOO_LARGE => {
                HttpError::new(status, "PAYLOAD_TOO_LARGE", "Request body is too large")
            }
            _ => HttpError::bad_request("BAD_REQUEST", "Request body could not be read"),
        })
}
