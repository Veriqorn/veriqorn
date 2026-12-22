//! Links to Playwright traces. The trace viewer loads a file with a link that
//! works for a short time and for one user.

use super::attachments::essence;
use crate::server::config::Config;
use axum::http::{HeaderMap, header::HOST};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// What a link gives access to. The route of the link also asks for the session
/// of this user, and checks that they still see the project.
#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceGrant {
    pub run_id: i32,
    pub attachment_id: String,
    pub project_id: String,
    pub user_id: String,
    /// Seconds since 1970.
    pub exp: i64,
}

fn key(config: &Config) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, config.trace_token_secret.as_bytes())
}

fn issue(config: &Config, grant: &TraceGrant) -> String {
    let payload = URL_SAFE_NO_PAD.encode(json!(grant).to_string());
    let signature = hmac::sign(&key(config), payload.as_bytes());
    format!("{payload}.{}", URL_SAFE_NO_PAD.encode(signature))
}

/// Returns `None` for a token that is forged or too old.
pub fn verify(config: &Config, token: &str) -> Option<TraceGrant> {
    let (payload, signature) = token.split_once('.')?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    hmac::verify(&key(config), payload.as_bytes(), &signature).ok()?;
    let grant: TraceGrant = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (grant.exp >= Utc::now().timestamp()).then_some(grant)
}

/// Whether the trace viewer can open the file. Reports often have text files
/// and pictures that are named after a stack trace; those are not for it.
pub fn is_trace(name: &str, content_type: &str, source: &str) -> bool {
    let essence = essence(content_type);
    if essence.contains("zip") || essence.contains("playwright-trace") {
        return true;
    }
    let readable = ["text/", "image/", "video/", "audio/"]
        .iter()
        .any(|kind| essence.starts_with(kind))
        || essence.ends_with("json")
        || essence.ends_with("xml")
        || essence == "application/pdf";
    let [name, source] = [name, source].map(str::to_lowercase);
    !readable
        && [&name, &source]
            .iter()
            .any(|name| name.ends_with(".zip") || name.contains(".trace") || name.contains("trace"))
}

/// Makes the links for the files of one response.
pub struct TraceLinks<'a> {
    pub config: &'a Config,
    pub base_url: String,
    pub run_id: i32,
    pub project_id: &'a str,
    pub user_id: i32,
    pub now: DateTime<Utc>,
}

impl TraceLinks<'_> {
    /// Adds the link to a file that is a trace.
    pub fn add_to(&self, attachment: &mut Value) {
        let text = |name: &str| attachment[name].as_str().unwrap_or_default();
        if !is_trace(text("name"), text("type"), text("source")) {
            return;
        }
        let expires = self.now + Duration::seconds(self.config.trace_token_seconds.into());
        let token = issue(
            self.config,
            &TraceGrant {
                run_id: self.run_id,
                attachment_id: text("id").to_owned(),
                project_id: self.project_id.to_owned(),
                user_id: self.user_id.to_string(),
                exp: expires.timestamp(),
            },
        );
        let base = &self.base_url;
        let asset = format!("{base}/api/v1/public/traces/{token}");
        let encoded: String = url::form_urlencoded::byte_serialize(asset.as_bytes()).collect();
        attachment["isTrace"] = json!(true);
        attachment["traceTokenExpiresAt"] = json!(crate::server::validation::to_iso(expires));
        attachment["traceViewerUrl"] =
            json!(format!("{base}/trace-viewer/index.html?trace={encoded}"));
        attachment["traceAssetUrl"] = json!(asset);
        // The interface shows the viewer in a frame only with this flag. The
        // policies of `trace_viewer` keep an uploaded page away from the origin.
        attachment["viewerSameOrigin"] = json!(true);
    }
}

/// The address of the server as the browser sees it. Without a trusted proxy it
/// is the first allowed origin, because the page and the API share one.
pub fn public_base_url(config: &Config, headers: &HeaderMap) -> String {
    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    let local = || format!("http://{}", host.unwrap_or("localhost"));
    if config.trusted_proxies == 0 {
        return config.cors_origins.first().cloned().unwrap_or_else(local);
    }
    // Everything to the left of what the trusted proxies wrote is client input.
    let forwarded = |name: &str| {
        let values: Vec<&str> = headers
            .get_all(name)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect();
        let index = values.len().saturating_sub(config.trusted_proxies);
        values.get(index).copied()
    };
    let scheme = match forwarded("x-forwarded-proto") {
        Some(scheme) if scheme.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    };
    match forwarded("x-forwarded-host").or(host) {
        Some(host) if is_authority(host) => format!("{scheme}://{host}"),
        _ => local(),
    }
}

fn is_authority(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(extra: &[(&str, &str)]) -> Config {
        Config::from_lookup(|name| {
            let given = extra.iter().find(|(key, _)| *key == name);
            let value = given.map(|(_, value)| *value).or(match name {
                "DATABASE_URL" => Some("postgresql://nobody@127.0.0.1:1/none"),
                "JWT_SECRET" => Some("synthetic"),
                "NODE_ENV" => Some("test"),
                _ => None,
            });
            value.map(str::to_owned)
        })
        .unwrap()
    }

    #[test]
    fn a_token_is_signed_and_expires() {
        let config = config(&[("TRACE_TOKEN_SECRET", "synthetic-trace-secret")]);
        let grant = |exp| TraceGrant {
            run_id: 7,
            attachment_id: "a".into(),
            project_id: "p".into(),
            user_id: "3".into(),
            exp,
        };
        let now = Utc::now().timestamp();
        let token = issue(&config, &grant(now + 60));
        assert_eq!(verify(&config, &token), Some(grant(now + 60)));
        assert_eq!(verify(&config, &issue(&config, &grant(now - 60))), None);

        let (payload, signature) = token.split_once('.').unwrap();
        let forged = URL_SAFE_NO_PAD.encode(json!(grant(now + 9999)).to_string());
        let other = self::config(&[("TRACE_TOKEN_SECRET", "another-trace-secret")]);
        assert_eq!(verify(&config, &format!("{forged}.{signature}")), None);
        assert_eq!(verify(&config, &format!("{payload}.")), None);
        assert_eq!(verify(&config, payload), None);
        assert_eq!(verify(&other, &token), None);
    }

    /// Made in Node.js the way `createTraceToken` of the Bun backend does it.
    #[test]
    fn a_token_has_the_format_of_the_bun_backend() {
        let config = config(&[("TRACE_TOKEN_SECRET", "synthetic-trace-secret")]);
        let token = "eyJydW5JZCI6NywiYXR0YWNobWVudElkIjoiYSIsInByb2plY3RJZCI6InAiLCJ1c2VySWQiOiIzIiwiZXhwIjo0MTAyNDQ0ODAwfQ.m7D9lBCaUpXh1I47i0f6z4xnrOA_DCg0tsaMwPSTq0s";
        assert_eq!(verify(&config, token).unwrap().run_id, 7);
    }

    #[test]
    fn only_archives_open_in_the_trace_viewer() {
        for (name, content_type, source) in [
            (
                "trace",
                "application/vnd.allure.playwright-trace",
                "1-attachment.zip",
            ),
            ("trace", "application/zip", "1-attachment"),
            ("Trace", "application/octet-stream", "1-attachment"),
            ("run", "", "run.trace"),
            ("archive", "", "FILES.ZIP"),
        ] {
            assert!(
                is_trace(name, content_type, source),
                "{name} {content_type}"
            );
        }
        for (name, content_type, source) in [
            ("Stack trace", "text/plain", "1-attachment.txt"),
            ("trace", "Text/Plain; charset=utf-8", "trace.log"),
            ("trace", "image/png", "trace.png"),
            ("traceId", "application/json", "1-attachment.json"),
            ("Screenshot", "image/png", "1.png"),
            ("log", "application/octet-stream", "1-attachment"),
        ] {
            assert!(
                !is_trace(name, content_type, source),
                "{name} {content_type}"
            );
        }
    }

    #[test]
    fn links_lead_to_the_address_that_the_browser_uses() {
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.append(*name, value.parse().unwrap());
            }
            headers
        };
        let origin = config(&[("CORS_ORIGINS", "https://qa.example.test,https://b.test")]);
        let spoofed = headers(&[("host", "a:1"), ("x-forwarded-host", "evil.test")]);
        assert_eq!(
            public_base_url(&origin, &spoofed),
            "https://qa.example.test"
        );

        let proxied = config(&[("BACKEND_TRUST_PROXY", "true")]);
        let forwarded = headers(&[
            ("host", "backend:3001"),
            ("x-forwarded-host", "evil.test, qa.example.test"),
            ("x-forwarded-proto", "http, https"),
        ]);
        assert_eq!(
            public_base_url(&proxied, &forwarded),
            "https://qa.example.test"
        );
        let direct = headers(&[("host", "backend:3001")]);
        assert_eq!(public_base_url(&proxied, &direct), "http://backend:3001");
        let broken = headers(&[("host", "backend"), ("x-forwarded-host", "a/b?c")]);
        assert_eq!(public_base_url(&proxied, &broken), "http://backend");
    }
}
