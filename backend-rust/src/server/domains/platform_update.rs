//! In-app updates. The server only reports and requests them: a separate update
//! agent downloads and installs releases.

use crate::server::{
    auth::{AdminUser, SessionOnly},
    config::UpdateAgent,
    error::HttpError,
    http::{Reply, ok},
    outbound,
    routes::Routes,
    state::ServerState,
    timestamps,
};
use axum::{
    body::Bytes,
    extract::State,
    http::{Method, Request, Response, StatusCode, Uri, header},
};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::time::Duration;

const STATUS: &str = "/api/v1/platform-update/status";
const JOBS: &str = "/api/v1/platform-update/jobs";
const AGENT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AGENT_RESPONSE: usize = 64 * 1024;

pub fn routes() -> Routes {
    Routes::default()
        .get(STATUS, status)
        .post(JOBS, request_job)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    id: String,
    status: JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum JobStatus {
    Idle,
    Queued,
    Running,
    Succeeded,
    Failed,
}

async fn status(_: AdminUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    let installed = &state.config.platform_version;
    let Some(agent) = &state.config.update_agent else {
        return Ok(ok(json!({
            "configured": false,
            "currentVersion": installed,
            "latestVersion": null,
            "updateAvailable": false,
            "releaseNotesUrl": null,
            "job": null,
        })));
    };
    let mut value = agent_request(&state, agent, Method::GET, "/v1/updates/status", None).await?;
    let job = value
        .remove("job")
        .and_then(|job| serde_json::from_value::<Job>(job).ok());
    let text = |name: &str| value.get(name).and_then(Value::as_str);
    Ok(ok(json!({
        "configured": true,
        "currentVersion": text("currentVersion").unwrap_or(installed),
        "latestVersion": text("latestVersion"),
        "updateAvailable": value.get("updateAvailable").and_then(Value::as_bool) == Some(true),
        "releaseNotesUrl": text("releaseNotesUrl").filter(|url| http_url(url).is_some()),
        "job": job,
    })))
}

async fn request_job(
    AdminUser(actor): AdminUser,
    _: SessionOnly,
    State(state): State<ServerState>,
) -> Result<Reply, HttpError> {
    let agent = state.config.update_agent.as_ref().ok_or_else(|| {
        HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "UPDATE_AGENT_NOT_CONFIGURED",
            "In-app updates have not been configured by this installation.",
        )
    })?;
    let body = json!({
        "requestedAt": timestamps::now(),
        "requestedBy": { "email": actor.email, "id": actor.id.to_string() },
    });
    let value = agent_request(&state, agent, Method::POST, "/v1/updates/jobs", Some(body)).await?;
    let job: Job = serde_json::from_value(Value::Object(value)).map_err(|_| invalid_response())?;
    if job.id.is_empty() || !matches!(job.status, JobStatus::Queued | JobStatus::Running) {
        return Err(invalid_response());
    }
    Ok(ok(job))
}

/// An absolute HTTP or HTTPS address without credentials.
fn http_url(raw: &str) -> Option<Uri> {
    let uri: Uri = raw.parse().ok()?;
    (matches!(uri.scheme_str(), Some("http" | "https"))
        && uri.host().is_some_and(|host| !host.is_empty())
        && uri
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@')))
    .then_some(uri)
}

/// Sends one request straight to the agent: no proxy, no redirect and no retry,
/// so the token reaches only the configured address and an update is requested
/// at most once.
async fn agent_request(
    state: &ServerState,
    agent: &UpdateAgent,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Map<String, Value>, HttpError> {
    let url = http_url(&format!("{}{path}", agent.url))
        .filter(|url| url.query().is_none())
        .ok_or_else(unavailable)?;
    let authority = url.authority().ok_or_else(unavailable)?;
    // A request on an open connection names only the path.
    let mut request = Request::builder()
        .method(method)
        .uri(url.path())
        .header(header::HOST, authority.as_str())
        .header(header::AUTHORIZATION, format!("Bearer {}", agent.token))
        .header(header::ACCEPT, "application/json");
    if body.is_some() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    let request = request
        .body(Full::new(Bytes::from(body)))
        .map_err(|_| unavailable())?;

    let exchange = async {
        // An IPv6 address is in brackets in a URL.
        let host = url.host().unwrap_or_default();
        let secure = url.scheme_str() == Some("https");
        let port = url.port_u16().unwrap_or(if secure { 443 } else { 80 });
        // The operator configures this address, so it may be a private one.
        let response = outbound::send(
            (host.trim_start_matches('[').trim_end_matches(']'), port),
            secure.then_some(host),
            &state.config.trust,
            request,
        )
        .await
        .map_err(|error| {
            eprintln!("Update agent: {error}");
            unavailable()
        })?;
        successful_body(response).await
    };
    let bytes = tokio::time::timeout(AGENT_TIMEOUT, exchange)
        .await
        .map_err(|_| unavailable())??;
    serde_json::from_slice(&bytes).map_err(|_| invalid_response())
}

/// Returns the body of a successful response.
async fn successful_body(response: Response<Incoming>) -> Result<Bytes, HttpError> {
    if !response.status().is_success() {
        return Err(invalid_response());
    }
    let body = Limited::new(response.into_body(), MAX_AGENT_RESPONSE)
        .collect()
        .await
        .map_err(|_| invalid_response())?;
    Ok(body.to_bytes())
}

fn unavailable() -> HttpError {
    HttpError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "UPDATE_AGENT_UNAVAILABLE",
        "The update agent is unavailable.",
    )
}

fn invalid_response() -> HttpError {
    HttpError::new(
        StatusCode::BAD_GATEWAY,
        "UPDATE_AGENT_ERROR",
        "The update agent returned an invalid response.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::{ADMIN_EMAIL, TestServer};
    use axum::{Router, http::HeaderMap, response::IntoResponse, routing};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::TcpListener;

    const TOKEN: &str = "synthetic-agent-token";

    #[test]
    fn only_plain_http_addresses_are_accepted() {
        for url in [
            "http://agent:8787/v1",
            "https://[::1]:8787",
            "https://example.test/releases/v1?tab=notes#top",
        ] {
            assert!(http_url(url).is_some(), "{url}");
        }
        for url in [
            "agent:8787",
            "/releases",
            "javascript:alert(1)",
            "ftp://example.test/x",
            "https://user:secret@example.test/",
        ] {
            assert!(http_url(url).is_none(), "{url}");
        }
    }

    /// An agent that checks the token. The first update request starts a job,
    /// a later one is refused like a running update.
    async fn fake_agent() -> String {
        fn allowed(headers: &HeaderMap) -> bool {
            headers
                .get(header::AUTHORIZATION)
                .is_some_and(|value| value == &format!("Bearer {TOKEN}"))
        }
        let jobs = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/agent/v1/updates/status",
                routing::get(async |headers: HeaderMap| {
                    if !allowed(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    axum::Json(json!({
                        "currentVersion": "v1.0.0",
                        "latestVersion": "v1.1.0",
                        "updateAvailable": true,
                        "releaseNotesUrl": "javascript:alert(1)",
                        "job": {"id": "upd_1", "status": "failed", "message": "synthetic"},
                        "internal": "hidden",
                    }))
                    .into_response()
                }),
            )
            .route(
                "/agent/v1/updates/jobs",
                routing::post(async move |headers: HeaderMap, body: String| {
                    let body: Value = serde_json::from_str(&body).unwrap();
                    if !allowed(&headers) || body["requestedBy"]["email"] != ADMIN_EMAIL {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if jobs.fetch_add(1, Ordering::SeqCst) > 0 {
                        return StatusCode::CONFLICT.into_response();
                    }
                    (
                        StatusCode::ACCEPTED,
                        axum::Json(json!({"id": "upd_2", "status": "running"})),
                    )
                        .into_response()
                }),
            )
            .route(
                "/large/v1/updates/status",
                routing::get(async || format!("{{\"a\":\"{}\"}}", "x".repeat(MAX_AGENT_RESPONSE))),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    async fn server_with_agent(url: &str) -> TestServer {
        TestServer::start_with(&[
            ("PLATFORM_UPDATE_AGENT_URL", url),
            ("PLATFORM_UPDATE_AGENT_TOKEN", TOKEN),
        ])
        .await
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn updates_go_through_the_agent() {
        let agent = fake_agent().await;
        let server = server_with_agent(&format!("{agent}/agent/")).await;
        let admin = server.admin().await;
        let (_, user) = server.user(&admin, "update-user@example.test").await;
        for (method, path) in [("GET", STATUS), ("POST", JOBS)] {
            assert_eq!(
                server.refusal(method, path, &user, Value::Null).await,
                "403 ADMIN_REQUIRED"
            );
        }
        assert_eq!(
            server.data("GET", STATUS, &admin, Value::Null).await,
            json!({
                "configured": true,
                "currentVersion": "v1.0.0",
                "latestVersion": "v1.1.0",
                "updateAvailable": true,
                "releaseNotesUrl": null,
                "job": {"id": "upd_1", "status": "failed", "message": "synthetic"},
            })
        );
        assert_eq!(
            server.data("POST", JOBS, &admin, Value::Null).await,
            json!({"id": "upd_2", "status": "running"})
        );
        assert_eq!(
            server.refusal("POST", JOBS, &admin, Value::Null).await,
            "502 UPDATE_AGENT_ERROR"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn agent_failures_have_stable_codes() {
        let agent = fake_agent().await;
        // A closed port.
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        for (url, expected) in [
            (format!("{agent}/large"), "502 UPDATE_AGENT_ERROR"),
            (format!("{agent}/missing"), "502 UPDATE_AGENT_ERROR"),
            (closed, "503 UPDATE_AGENT_UNAVAILABLE"),
            ("not a url".to_owned(), "503 UPDATE_AGENT_UNAVAILABLE"),
        ] {
            let server = server_with_agent(&url).await;
            let admin = server.admin().await;
            assert_eq!(
                server.refusal("GET", STATUS, &admin, Value::Null).await,
                expected,
                "{url}"
            );
        }

        let server = TestServer::start().await;
        let admin = server.admin().await;
        assert_eq!(
            server.data("GET", STATUS, &admin, Value::Null).await,
            json!({
                "configured": false,
                "currentVersion": "dev",
                "latestVersion": null,
                "updateAvailable": false,
                "releaseNotesUrl": null,
                "job": null,
            })
        );
        assert_eq!(
            server.refusal("POST", JOBS, &admin, Value::Null).await,
            "503 UPDATE_AGENT_NOT_CONFIGURED"
        );
    }
}
