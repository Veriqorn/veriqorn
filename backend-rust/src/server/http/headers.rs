use crate::server::config::Config;
use axum::http::{
    HeaderMap, HeaderName, HeaderValue,
    header::{
        ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
        ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, CONTENT_SECURITY_POLICY, ORIGIN,
        REFERRER_POLICY, STRICT_TRANSPORT_SECURITY, VARY, X_CONTENT_TYPE_OPTIONS, X_XSS_PROTECTION,
    },
};

/// The request origin when it is allowed, else the first configured origin.
pub(super) fn allowed_origin(config: &Config, request: &HeaderMap) -> Option<HeaderValue> {
    let origin = request.get(ORIGIN).filter(|origin| {
        config
            .cors_origins
            .iter()
            .any(|o| o.as_bytes() == origin.as_bytes())
    });
    origin.cloned().or_else(|| {
        config
            .cors_origins
            .first()
            .and_then(|origin| origin.parse().ok())
    })
}

/// Adds CORS and security headers. A header the handler already set wins, so a
/// file response can carry a stricter policy.
pub(super) fn apply(config: &Config, origin: Option<HeaderValue>, headers: &mut HeaderMap) {
    if let Some(origin) = origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    headers.append(VARY, HeaderValue::from_static("Origin"));
    let mut set = |name: HeaderName, value: &'static str| {
        headers
            .entry(name)
            .or_insert(HeaderValue::from_static(value));
    };
    set(ACCESS_CONTROL_ALLOW_CREDENTIALS, "true");
    set(
        ACCESS_CONTROL_ALLOW_METHODS,
        "GET,POST,PUT,PATCH,DELETE,OPTIONS",
    );
    set(
        ACCESS_CONTROL_ALLOW_HEADERS,
        "Content-Type, Accept, Authorization, X-Requested-With, X-Request-Id",
    );
    set(X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(REFERRER_POLICY, "strict-origin-when-cross-origin");
    set(X_XSS_PROTECTION, "0");
    if config.secure_cookies {
        set(
            STRICT_TRANSPORT_SECURITY,
            "max-age=31536000; includeSubDomains",
        );
    }
    let policy = format!(
        "default-src 'self'; frame-ancestors 'self' {}; img-src 'self' data: blob: https:",
        config.cors_origins.join(" ")
    );
    if let Ok(policy) = policy.parse() {
        headers.entry(CONTENT_SECURITY_POLICY).or_insert(policy);
    }
}
