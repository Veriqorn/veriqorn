//! Public response envelopes.
//!
//! A handler returns [`Reply`] or `HttpError`. Both travel as a response
//! extension, and [`render`] writes the JSON once, when the path is known.

use crate::server::{error::HttpError, timestamps};
use axum::{
    body::Body,
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{ALLOW, CONTENT_LENGTH, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::Value;

/// The `data` of a response on its way to [`render`].
#[derive(Clone)]
struct Payload(Value);

/// A successful response: `{"success": true, "data": …}`.
pub struct Reply {
    payload: Result<Payload, String>,
    headers: HeaderMap,
}

pub fn ok(data: impl Serialize) -> Reply {
    Reply {
        payload: serde_json::to_value(data)
            .map(Payload)
            .map_err(|error| error.to_string()),
        headers: HeaderMap::new(),
    }
}

pub fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

impl Reply {
    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.append(name, value);
        self
    }
}

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        match self.payload {
            Ok(payload) => {
                let mut response = self.headers.into_response();
                response.extensions_mut().insert(payload);
                response
            }
            Err(cause) => HttpError::internal(cause).into_response(),
        }
    }
}

pub(in crate::server) fn error_response(error: HttpError) -> Response {
    let mut response = error.status.into_response();
    response.extensions_mut().insert(error);
    response
}

#[derive(Serialize)]
struct SuccessEnvelope<'a> {
    success: bool,
    data: Value,
    path: &'a str,
    timestamp: String,
}

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    success: bool,
    error: ErrorBody<'a>,
    path: &'a str,
    timestamp: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<&'a Value>,
    correlation_id: String,
}

pub(super) fn render(response: Response, path: &str) -> Response {
    let (mut parts, body) = response.into_parts();
    let timestamp = timestamps::now();
    let json = if let Some(Payload(data)) = parts.extensions.remove::<Payload>() {
        serde_json::to_vec(&SuccessEnvelope {
            success: true,
            data,
            path,
            timestamp,
        })
    } else if let Some(error) = parts
        .extensions
        .remove::<HttpError>()
        .or_else(|| framework_error(parts.status))
    {
        parts.status = error.status;
        parts.headers.remove(ALLOW);
        serde_json::to_vec(&ErrorEnvelope {
            success: false,
            error: ErrorBody {
                code: error.code,
                message: &error.message,
                details: error.details.as_ref(),
                correlation_id: error.correlation_id.to_string(),
            },
            path,
            timestamp,
        })
    } else {
        return Response::from_parts(parts, body);
    };
    let json = json.expect("envelopes hold only string keys");
    parts.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=utf-8"),
    );
    parts.headers.insert(CONTENT_LENGTH, json.len().into());
    Response::from_parts(parts, Body::from(json))
}

/// Errors that axum answers itself, before a handler runs.
fn framework_error(status: StatusCode) -> Option<HttpError> {
    match status {
        // Bun does not tell a wrong method from a wrong path.
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
            Some(HttpError::route_not_found())
        }
        StatusCode::PAYLOAD_TOO_LARGE => Some(HttpError::new(
            status,
            "PAYLOAD_TOO_LARGE",
            "Request body is too large",
        )),
        _ if status.is_client_error() => {
            Some(HttpError::new(status, "BAD_REQUEST", "Invalid request"))
        }
        _ if status.is_server_error() => Some(HttpError::internal(status)),
        _ => None,
    }
}
