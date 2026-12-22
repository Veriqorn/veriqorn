//! The `auth_token` session cookie.

use crate::server::config::Config;
use axum::http::{
    HeaderMap, HeaderValue,
    header::{AUTHORIZATION, COOKIE},
};

const NAME: &str = "auth_token";
pub const SESSION_SECONDS: u64 = 60 * 60 * 24;

pub fn session_cookie(config: &Config, token: &str) -> HeaderValue {
    build(config, token, &format!("Max-Age={SESSION_SECONDS}"), "")
}

pub fn expired_session_cookie(config: &Config) -> HeaderValue {
    build(
        config,
        "",
        "Max-Age=0",
        "; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
    )
}

fn build(config: &Config, value: &str, max_age: &str, expires: &str) -> HeaderValue {
    let domain = config
        .cookie_domain
        .as_ref()
        .map_or(String::new(), |domain| format!("; Domain={domain}"));
    let secure = if config.secure_cookies {
        "; Secure"
    } else {
        ""
    };
    HeaderValue::try_from(format!(
        "{NAME}={value}; {max_age}{domain}; Path=/{expires}; HttpOnly{secure}; SameSite=Lax"
    ))
    .expect("the token and the configured domain are visible ASCII")
}

/// Reads the credential: a bearer header wins over the cookie.
pub fn read_token(headers: &HeaderMap) -> Option<&str> {
    let bearer = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_at_checked(7)?;
            scheme.eq_ignore_ascii_case("bearer ").then(|| token.trim())
        });
    bearer
        .or_else(|| {
            headers
                .get_all(COOKIE)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(';'))
                .filter_map(|pair| pair.split_once('='))
                .find(|(name, _)| name.trim() == NAME)
                .map(|(_, value)| value.trim().trim_matches('"'))
        })
        .filter(|token| !token.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(values: &[(axum::http::HeaderName, &str)]) -> HeaderMap {
        values
            .iter()
            .map(|(name, value)| (name.clone(), value.parse().unwrap()))
            .collect()
    }

    #[test]
    fn bearer_header_wins_over_the_cookie() {
        let cookie = (COOKIE, "theme=dark; auth_token=from-cookie; x=1");
        let read = |values: &[(axum::http::HeaderName, &str)]| {
            read_token(&headers(values)).map(str::to_owned)
        };
        assert_eq!(
            read(std::slice::from_ref(&cookie)).as_deref(),
            Some("from-cookie")
        );
        assert_eq!(
            read(&[(AUTHORIZATION, "bearer from-header"), cookie.clone()]).as_deref(),
            Some("from-header")
        );
        assert_eq!(
            read(&[(AUTHORIZATION, "Basic abc"), cookie.clone()]).as_deref(),
            Some("from-cookie")
        );
        // An empty bearer value is an attempt without a token, not a cookie login.
        assert_eq!(read(&[(AUTHORIZATION, "Bearer  "), cookie]), None);
        assert_eq!(read(&[(COOKIE, "auth_token=")]), None);
        assert_eq!(read(&[]), None);
    }
}
