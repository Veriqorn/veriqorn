//! HTTP behavior shared by every route: envelopes, headers, CORS, limits.

mod body;
pub mod cookies;
mod headers;
pub(super) mod rate_limit;
mod reply;
pub mod serve;
pub mod sse;

pub use body::JsonBody;
pub(super) use reply::error_response;
pub use reply::{Reply, no_content, ok};

use super::{error::HttpError, state::ServerState};
use axum::{
    body::HttpBody,
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, Method, StatusCode, Uri, header, uri::PathAndQuery},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::net::SocketAddr;

/// JSON bodies are small. A route that takes more sets its own limit.
pub const DEFAULT_BODY_LIMIT: usize = 1024 * 1024;

/// The longest path with its query. No route needs more, and the path is copied
/// and answered before anyone has signed in.
const URI_LIMIT: usize = 8 * 1024;

/// A refused body up to this size has usually arrived with the headers.
const SMALL_BODY: u64 = 16 * 1024;

/// Wraps the whole router, so it also covers unknown routes and preflights.
pub(super) async fn pipeline(
    State(state): State<ServerState>,
    mut request: Request,
    next: Next,
) -> Response {
    let too_long = request
        .uri()
        .path_and_query()
        .is_some_and(|target| target.as_str().len() > URI_LIMIT);
    let path = if too_long {
        String::new()
    } else {
        request.uri().path().to_owned()
    };
    let origin = headers::allowed_origin(&state.config, request.headers());
    let large_body = request
        .body()
        .size_hint()
        .upper()
        .is_none_or(|size| size > SMALL_BODY);
    normalize_path(&mut request);

    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(address)| address.ip());
    let client = rate_limit::client_address(request.headers(), peer, state.config.trusted_proxies);
    let response = if too_long {
        HttpError::new(
            StatusCode::URI_TOO_LONG,
            "URI_TOO_LONG",
            "The address of the request is too long",
        )
        .into_response()
    } else if let Err(error) =
        state
            .rate_limiter
            .check(client, request.method(), request.uri().path())
    {
        error.into_response()
    } else if request.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };

    let mut response = reply::render(response, &path);
    headers::apply(&state.config, origin, response.headers_mut());
    if large_body && response.status().is_client_error() {
        // hyper drops the connection when a body was not read to its end. The
        // client must know, or its next request on the connection fails.
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// `/projects/` and `/projects` are the same route, as in Bun.
fn normalize_path(request: &mut Request) {
    let path = request.uri().path();
    let trimmed = path.trim_end_matches('/');
    if trimmed.len() == path.len() || trimmed.is_empty() {
        return;
    }
    let target = match request.uri().query() {
        Some(query) => format!("{trimmed}?{query}"),
        None => trimmed.to_owned(),
    };
    if let Ok(target) = PathAndQuery::try_from(target) {
        let mut parts = request.uri().clone().into_parts();
        parts.path_and_query = Some(target);
        if let Ok(uri) = Uri::from_parts(parts) {
            *request.uri_mut() = uri;
        }
    }
}
