//! Webhooks of source hosts. A push starts an index job of the system project.
//!
//! The caller has no account. It proves with a shared secret that it is the
//! configured host, so the secret is checked before anything else happens.

use crate::server::{
    ai::{auto_index, read_setting, write_setting},
    auth::{CurrentUser, confirm_admin},
    error::HttpError,
    http::{Reply, ok},
    routes::Routes,
    state::ServerState,
};
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
};
use http_body_util::BodyExt;
use ring::hmac;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The providers with their canonical and their old path.
const PROVIDERS: [(&str, &str, &str); 5] = [
    ("github", "/api/v1/webhooks/github", "/webhooks/github"),
    ("gitlab", "/api/v1/webhooks/gitlab", "/webhooks/gitlab"),
    (
        "bitbucket",
        "/api/v1/webhooks/bitbucket",
        "/webhooks/bitbucket",
    ),
    (
        "azure-devops",
        "/api/v1/webhooks/azure-devops",
        "/webhooks/azure-devops",
    ),
    ("generic", "/api/v1/webhooks/generic", "/webhooks/generic"),
];
const SECRETS: &str = "webhookSecrets";
/// The largest payload that GitHub sends.
const MAX_BODY: usize = 25 * 1024 * 1024;

pub fn routes() -> Routes {
    PROVIDERS
        .into_iter()
        .fold(Routes::default(), |routes, (provider, path, old)| {
            let accept = move |State(state): State<ServerState>, request: Request| {
                accept(provider, state, request)
            };
            routes
                .post(path, accept)
                .legacy(Method::POST, old, path, accept)
        })
}

async fn accept(
    provider: &'static str,
    state: ServerState,
    request: Request,
) -> Result<Reply, HttpError> {
    let names: &[&str] = if provider == "gitlab" {
        &["x-gitlab-token"]
    } else {
        &[
            "x-hub-signature-256",
            "x-hub-signature",
            "x-veriqorn-signature",
        ]
    };
    let supplied = names.iter().find_map(|name| request.headers().get(*name));
    let supplied = supplied.cloned().ok_or_else(|| {
        HttpError::unauthorized(
            "WEBHOOK_SIGNATURE_REQUIRED",
            "Webhook signature is required",
        )
    })?;
    let stored = read_setting(&state, SECRETS).await?;
    let stored: Value = stored
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let secret = stored[provider].as_str().unwrap_or_default();
    if secret.is_empty() {
        return Err(HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "WEBHOOK_NOT_CONFIGURED",
            "Webhook secret is not configured",
        ));
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let signature = sign(&key, request).await?;
    let expected = if provider == "gitlab" {
        secret.to_owned()
    } else {
        format!("sha256={signature}")
    };
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(HttpError::unauthorized(
            "WEBHOOK_SIGNATURE_INVALID",
            "Webhook signature is invalid",
        ));
    }
    let job = auto_index::trigger(&state, "webhook").await?;
    Ok(ok(json!({
        "received": true,
        "provider": provider,
        "indexJobId": job.id,
        "indexingStatus": job.status,
    })))
}

/// Compares a supplied secret in a time that depends only on its length.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

/// The signature of the body as it was sent. The body is not kept in memory.
async fn sign(key: &hmac::Key, request: Request) -> Result<String, HttpError> {
    let mut context = hmac::Context::with_key(key);
    let mut body = request.into_body();
    let mut size = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame
            .map_err(|_| HttpError::bad_request("BAD_REQUEST", "Request body could not be read"))?;
        if let Some(data) = frame.data_ref() {
            size += data.len();
            if size > MAX_BODY {
                return Err(HttpError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "PAYLOAD_TOO_LARGE",
                    "Request body is too large",
                ));
            }
            context.update(data);
        }
    }
    Ok(crate::server::hex(context.sign().as_ref()))
}

/// Replaces the secret of a provider and returns the new one.
pub(super) async fn new_secret(
    state: &ServerState,
    admin: &CurrentUser,
    provider: &str,
) -> Result<String, HttpError> {
    if !PROVIDERS.iter().any(|(known, ..)| *known == provider) {
        return Err(HttpError::bad_request(
            "WEBHOOK_VALIDATION",
            "provider must be one of: github, gitlab, bitbucket, azure-devops, generic",
        ));
    }
    let secret = Uuid::new_v4().simple().to_string();
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, admin).await?;
    // Two changes at once must not lose one of the secrets.
    transaction
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('veriqorn/webhook-secrets', 0))",
            &[],
        )
        .await?;
    let row = transaction
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1",
            &[&SECRETS],
        )
        .await?;
    let mut secrets: Map<String, Value> = row
        .and_then(|row| serde_json::from_str(row.get(0)).ok())
        .unwrap_or_default();
    secrets.insert(provider.to_owned(), secret.clone().into());
    let value = Value::Object(secrets).to_string();
    write_setting(&transaction, SECRETS, &value).await?;
    transaction.commit().await?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{
        ai::testing::{AiServer, Directory},
        app, domains,
    };
    use axum::{body::Body, body::to_bytes};
    use tower::ServiceExt;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_signed_push_starts_a_job() {
        const SECRET: &str = "/api/v1/ai/auto-index/webhook-secrets/regenerations";
        let directory = Directory::new();
        directory.write("a.ts", "export const a = 1;");
        let ai = AiServer::start(&[], &[&directory]).await;
        ai.index("default", &[("app", &directory)]).await;
        let app = app(domains::routes(), ai.server.state.clone());
        let send = async |path: &str, header: &str, value: &str, body: &str| {
            let request = Request::post(path).header(header, value);
            let request = request.body(Body::from(body.to_owned())).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        };
        let hub = "x-hub-signature-256";
        let github = "/api/v1/webhooks/github";
        let reply = send(github, hub, "sha256=0", "{}").await;
        assert_eq!(reply["error"]["code"], "WEBHOOK_NOT_CONFIGURED");
        let secret = async |provider: &str| {
            let reply = ai.post(SECRET, json!({"provider": provider})).await;
            assert_eq!(reply["provider"], provider);
            reply["secret"].as_str().unwrap().to_owned()
        };
        let (github_secret, gitlab_secret) = (secret("github").await, secret("gitlab").await);
        // The signature covers the bytes, not the JSON.
        let body = "{ \"ref\":  \"refs/heads/main\" }";
        let key = hmac::Key::new(hmac::HMAC_SHA256, github_secret.as_bytes());
        let signature = crate::server::hex(hmac::sign(&key, body.as_bytes()).as_ref());
        let signature = format!("sha256={signature}");
        for path in [github, "/webhooks/github"] {
            let reply = send(path, hub, &signature, body).await;
            assert_eq!(reply["data"]["provider"], "github", "{reply}");
            let id = reply["data"]["indexJobId"].as_str().unwrap();
            assert_eq!(ai.finished(id).await["status"], "completed");
        }
        let gitlab = "/api/v1/webhooks/gitlab";
        let reply = send(gitlab, "x-gitlab-token", &gitlab_secret, body).await;
        assert_eq!(reply["data"]["received"], true);
        // A job that runs would change between the two looks at the list.
        ai.finished(reply["data"]["indexJobId"].as_str().unwrap())
            .await;
        let jobs = ai.get("/api/v1/ai/index-jobs").await;
        for (path, header, value, body, code) in [
            (github, hub, &*signature, "{}", "WEBHOOK_SIGNATURE_INVALID"),
            (github, "x-other", "1", body, "WEBHOOK_SIGNATURE_REQUIRED"),
            (
                gitlab,
                "x-gitlab-token",
                &*github_secret,
                body,
                "WEBHOOK_SIGNATURE_INVALID",
            ),
            (gitlab, hub, &*signature, body, "WEBHOOK_SIGNATURE_REQUIRED"),
        ] {
            let reply = send(path, header, value, body).await;
            assert_eq!(reply["error"]["code"], code, "{path}");
        }
        assert_eq!(ai.get("/api/v1/ai/index-jobs").await, jobs);
        let body = json!({"provider": "other"});
        let refused = ai.server.refusal("POST", SECRET, &ai.admin, body).await;
        assert_eq!(refused, "400 WEBHOOK_VALIDATION");
        // The settings page shows the secrets to administrators, as in Bun.
        let shown = ai.get("/api/v1/settings/webhookSecrets").await;
        assert_eq!(shown["value"]["gitlab"], gitlab_secret);
    }
}
