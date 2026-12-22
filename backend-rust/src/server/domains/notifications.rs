//! Notifications of a project: rules, history and a test delivery. [`runs`] sends
//! the notifications about completed runs.

pub mod runs;

use crate::{
    notifications::{insert_delivery, read_history, read_rules, write_rules},
    server::{
        auth::{
            CurrentUser, ProjectMaintainer, ProjectViewer, SessionOnly,
            project::{self, ProjectRole},
        },
        error::HttpError,
        http::{JsonBody, Reply, ok},
        routes::Routes,
        state::ServerState,
        timestamps::{now, publish},
        validation,
    },
};
use axum::{
    extract::{Request, State},
    http::Uri,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub fn routes() -> Routes {
    const RULES: &str = "/api/v1/projects/{projectId}/notification-rules";
    Routes::default()
        .get("/api/v1/notifications/contract", contract)
        .get(
            "/api/v1/projects/{projectId}/notification-deliveries",
            history,
        )
        .get(RULES, get_rules)
        .put(RULES, set_rules)
        .post(
            "/api/v1/projects/{projectId}/notification-rules/test-delivery",
            test_delivery,
        )
}

async fn contract(_: CurrentUser) -> Reply {
    ok(json!({
        "version": "1.0",
        "generatedAt": now(),
        "eventTypes": ["run-completion", "run-failed", "run-broken"],
        "destinationTypes": ["slack", "telegram", "email", "webhook"],
        "deliveryModes": ["summary", "per-test"],
        "messageModes": ["summary", "failures", "summary+failures"],
        "defaults": {
            "rules": {
                "enabled": false,
                "events": ["run-completion"],
                "deliveryMode": "summary",
                "deliveryDelaySeconds": 0,
                "messageMode": "summary",
                "sendWhenFailedOnly": false,
                "sendCompletionNotice": true
            },
            "templates": {
                "summary": "Test run completed: {{run.name}}",
                "failure": "Test run failed: {{run.name}}"
            }
        }
    }))
}

async fn history(
    State(state): State<ServerState>,
    access: ProjectViewer,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let params = validation::query(&uri);
    let limit = number(&params["limit"])
        .filter(|value| *value != 0.0)
        .unwrap_or(50.0);
    if !(1.0..=f64::from(i32::MAX)).contains(&limit) || limit.fract() != 0.0 {
        return Err(HttpError::bad_request("INVALID_LIMIT", "Invalid limit"));
    }
    let status = nonempty(&params["status"]).map(str::to_owned);
    if status.as_ref().is_some_and(|value| value.contains('\0')) {
        return Err(HttpError::bad_request("INVALID_STATUS", "Invalid status"));
    }
    let run_id = if nonempty(&params["runId"]).is_some() {
        let run_id = number(&params["runId"])
            .filter(|value| (1.0..=f64::from(i32::MAX)).contains(value) && value.fract() == 0.0)
            .ok_or_else(|| HttpError::bad_request("INVALID_RUN_ID", "Invalid run id"))?;
        Some(run_id as i32)
    } else {
        None
    };
    let db = state.db().await?;
    let history = read_history(&**db, &access.project_id, &status, &run_id, limit as i64).await?;
    Ok(ok(publish(
        Value::Array(history),
        &["createdAt", "deliveredAt"],
    )))
}

async fn get_rules(
    State(state): State<ServerState>,
    access: ProjectViewer,
    session: Result<SessionOnly, HttpError>,
) -> Result<Reply, HttpError> {
    let mut rules = load_rules(&state, &access.project_id).await?;
    if !access.maintains || session.is_err() {
        mask_secrets(&mut rules);
    }
    Ok(ok(rules))
}

/// What a viewer and an API key see in place of a secret.
const MASKED: &str = "********";

/// The address of a webhook is its secret. Rules have no fixed schema, so this
/// hides every field named like a secret and every other text that is a URL.
fn mask_secrets(value: &mut Value) {
    const SECRET_NAMES: &[&str] = &[
        "url",
        "token",
        "secret",
        "password",
        "header",
        "authorization",
    ];
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                let name = name.to_ascii_lowercase();
                if !SECRET_NAMES.iter().any(|secret| name.contains(secret)) {
                    mask_secrets(value);
                } else if !value.is_null() && value.as_str() != Some("") {
                    *value = json!(MASKED);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_secrets),
        Value::String(text) if text.contains("://") => *text = MASKED.to_owned(),
        _ => {}
    }
}

async fn load_rules(state: &ServerState, project: &str) -> Result<Value, HttpError> {
    let db = state.db().await?;
    Ok(read_rules(&**db, project)
        .await?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|rules| !rules.is_null())
        .unwrap_or_else(|| json!({})))
}

async fn set_rules(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    _: SessionOnly,
    JsonBody(rules): JsonBody,
) -> Result<Reply, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, &access.project_id, role).await?;
    write_rules(&*transaction, &access.project_id, &rules.to_string()).await?;
    transaction.commit().await?;
    Ok(ok(rules))
}

async fn test_delivery(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    request: Request,
) -> Result<Reply, HttpError> {
    let input = JsonBody::optional(request, &state)
        .await?
        .unwrap_or_else(|| json!({}));
    let destination_id = validation::check(
        &input,
        "NOTIFICATION_VALIDATION",
        "Invalid test delivery payload",
        |fields| fields.text("destinationId").optional(),
    )?;
    let project = &access.project_id;
    // The body arrives after the role check, and sending cannot be undone.
    let grant = project::grant(&state, &access.user, project).await?;
    grant.require_active()?;
    grant.require(ProjectRole::Maintainer)?;
    let rules = load_rules(&state, project).await?;
    let payload = json!({
        "event": "test-run.completed",
        "projectId": project,
        "runName": "Test notification",
        "status": "completed",
        "total": 3,
        "passed": 3,
        "failed": 0,
        "skipped": 0,
        "sentAt": now(),
        "message": "This is a test delivery from Veriqorn notifications."
    });
    let slack = json!({"text": "Test notification: completed (3/3 passed)"});
    let mut results = Vec::new();
    let requested = destination_id.as_deref().filter(|id| !id.is_empty());
    for destination in
        destinations(&rules).filter(|destination| requested.is_none_or(|id| id == destination.id))
    {
        // A destination that was never contacted gets no history record.
        let Some(url) = destination.url else {
            results.push(json!({
                "destinationId": destination.id,
                "status": "skipped",
                "error": "Destination has no URL configured",
            }));
            continue;
        };
        let body = if destination.kind == "slack" {
            &slack
        } else {
            &payload
        };
        let (status, error, code) = send(&state, url, body).await;
        let mut result = json!({"destinationId": destination.id, "status": status});
        if let Some(error) = &error {
            result["error"] = json!(error);
        }
        results.push(result);
        let record = json!({
            "event": "test.manual",
            "destinationId": destination.id,
            "destinationType": destination.kind,
            "status": status,
            "attempt": 1,
            "triggeredBy": "manual-test",
            "dedupeKey": format!("test-delivery:{}", Uuid::new_v4()),
            "deliveredAt": (status == "sent").then(now),
            "timeZone": "UTC",
            "responseCode": code,
            "errorMessage": error,
        });
        // Once the remote endpoint has been contacted, report that result even
        // if history could not be committed. The request must not be replayed.
        if let Err(error) = record_delivery(&state, project, &record).await {
            eprintln!("Unable to record manual notification delivery: {error}");
        }
    }
    let count = |status: &str| {
        results
            .iter()
            .filter(|result| result["status"] == status)
            .count()
    };
    Ok(ok(json!({
        "sent": count("sent"),
        "failed": count("failed"),
        "skipped": count("skipped"),
        "results": results,
    })))
}

/// Returns the status for the history, the error and the HTTP status.
async fn send(
    state: &ServerState,
    url: &str,
    body: &Value,
) -> (&'static str, Option<String>, Option<u16>) {
    let config = &state.config;
    match config.outbound.post(url, body, &config.trust).await {
        Ok(code) if code.is_success() => ("sent", None, Some(code.as_u16())),
        Ok(code) => {
            let code = code.as_u16();
            ("failed", Some(format!("HTTP {code}")), Some(code))
        }
        Err(error) => ("failed", Some(error.message.into_owned()), None),
    }
}

async fn record_delivery(
    state: &ServerState,
    project_id: &str,
    record: &Value,
) -> Result<(), HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    project::lock_active(&transaction, project_id).await?;
    insert_delivery(&*transaction, project_id, record).await?;
    transaction.commit().await?;
    Ok(())
}

struct Destination<'a> {
    id: &'a str,
    kind: &'a str,
    url: Option<&'a str>,
}

fn destinations(rules: &Value) -> impl Iterator<Item = Destination<'_>> {
    rules["destinations"]
        .as_array()
        .or_else(|| rules["rules"]["destinations"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|destination| {
            let id = nonempty(&destination["id"])?;
            if destination
                .get("enabled")
                .is_some_and(|enabled| match enabled {
                    Value::Null | Value::Bool(false) => true,
                    Value::Number(value) => value.as_f64() == Some(0.0),
                    Value::String(value) => value.is_empty(),
                    _ => false,
                })
            {
                return None;
            }
            let kind = destination["type"]
                .as_str()
                .filter(|kind| ["slack", "telegram", "email"].contains(kind))
                .unwrap_or("webhook");
            let url = destination["url"]
                .as_str()
                .or_else(|| destination["webhookUrl"].as_str())
                .filter(|url| !url.is_empty());
            Some(Destination { id, kind, url })
        })
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

fn number(value: &Value) -> Option<f64> {
    value.as_str()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn rules_are_kept_and_refused_deliveries_are_recorded() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let path = format!("/api/v1/projects/{}", project["id"].as_str().unwrap());
        let rules_path = format!("{path}/notification-rules");
        let test_path = format!("{rules_path}/test-delivery");
        let history_path = format!("{path}/notification-deliveries");
        let member = json!({"userId": id, "projectRole": "viewer"});
        server
            .data("POST", &format!("{path}/members"), &admin, member)
            .await;

        let contract = server
            .data("GET", "/api/v1/notifications/contract", &user, Value::Null)
            .await;
        assert_eq!(contract["version"], "1.0");
        let empty = server.data("GET", &rules_path, &user, Value::Null).await;
        assert_eq!(empty, json!({}));

        let rules = json!({"enabled": true, "destinations": [
            {"id": "refused", "type": "webhook", "url": "http://127.0.0.1:9/hook"},
            {"id": "empty"},
            {"id": "off", "enabled": false, "url": "http://127.0.0.1:9/hook"},
        ]});
        let refused = server
            .refusal("PUT", &rules_path, &user, rules.clone())
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        server.data("PUT", &rules_path, &admin, rules.clone()).await;
        assert_eq!(
            server.data("GET", &rules_path, &admin, Value::Null).await,
            rules
        );
        // A viewer learns that an address is set, but not the address.
        let seen = server.data("GET", &rules_path, &user, Value::Null).await;
        assert_eq!(seen["destinations"][0]["url"], MASKED);
        assert_eq!(seen["destinations"][0]["id"], "refused");
        assert!(!seen.to_string().contains("127.0.0.1"), "{seen}");

        let refused = server.refusal("POST", &test_path, &user, json!({})).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let refused = server
            .refusal("POST", &test_path, &admin, json!({"destinationId": 1}))
            .await;
        assert_eq!(refused, "400 NOTIFICATION_VALIDATION");
        let report = server.data("POST", &test_path, &admin, Value::Null).await;
        assert_eq!(report["sent"], 0);
        assert_eq!(report["failed"], 1);
        assert_eq!(report["skipped"], 1);
        assert_eq!(
            report["results"][0]["error"],
            "Outbound host is not allowlisted"
        );

        let history = server.data("GET", &history_path, &user, Value::Null).await;
        assert_eq!(history.as_array().unwrap().len(), 1);
        assert_eq!(history[0]["destinationId"], "refused");
        assert_eq!(history[0]["triggeredBy"], "manual-test");
        assert!(history[0]["createdAt"].as_str().unwrap().ends_with('Z'));
        let filtered = format!("{history_path}?status=sent&limit=1");
        assert_eq!(
            server.data("GET", &filtered, &user, Value::Null).await,
            json!([])
        );
        for (query, code) in [("limit=-1", "INVALID_LIMIT"), ("runId=x", "INVALID_RUN_ID")] {
            let url = format!("{history_path}?{query}");
            let refused = server.refusal("GET", &url, &user, Value::Null).await;
            assert_eq!(refused, format!("400 {code}"));
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_api_key_sets_no_address_and_sees_none() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let key = json!({"name": "ci"});
        let key = server
            .data("POST", "/api/v1/me/api-keys", &admin, key)
            .await;
        let key = key["key"].as_str().unwrap();
        let path = "/api/v1/projects/default/notification-rules";
        let rules = json!({"enabled": true, "destinations": [
            {"id": "ops", "type": "slack", "url": "https://hooks.example.test/secret"},
        ]});
        let refused = server.refusal("PUT", path, key, rules.clone()).await;
        assert_eq!(refused, "403 API_KEY_NEEDS_SESSION");
        server.data("PUT", path, &admin, rules.clone()).await;
        let seen = server.data("GET", path, key, Value::Null).await;
        assert_eq!(seen["destinations"][0]["url"], MASKED);
        assert_eq!(server.data("GET", path, &admin, Value::Null).await, rules);
        // A test message goes to the stored address and ends with that.
        let path = format!("{path}/test-delivery");
        let report = server.data("POST", &path, key, Value::Null).await;
        assert_eq!(report["failed"], 1);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let path = format!("/api/v1/projects/{}", project["id"].as_str().unwrap());
        let member = json!({"userId": id, "projectRole": "maintainer"});
        let members = format!("{path}/members");
        server.data("POST", &members, &admin, member).await;
        let rules_path = format!("{path}/notification-rules");
        let withdraw = format!(r#"DELETE FROM public.project_membership WHERE "userId" = {id}"#);
        let refused = server
            .refusal_after(&withdraw, "PUT", &rules_path, &user, json!({}))
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        assert_eq!(
            server.data("GET", &rules_path, &admin, Value::Null).await,
            json!({})
        );
    }

    #[test]
    fn every_secret_is_masked_for_viewers() {
        let mut rules = json!({"enabled": true, "rules": {"destinations": [{
            "id": "one", "name": "Ops", "channel": "#ops", "url": "",
            "webhookUrl": "hooks.example.test/secret", "botToken": "secret",
            "headers": {"x-key": "secret"}, "note": "see https://example.test/secret",
        }]}});
        mask_secrets(&mut rules);
        assert_eq!(
            rules,
            json!({"enabled": true, "rules": {"destinations": [{
                "id": "one", "name": "Ops", "channel": "#ops", "url": "",
                "webhookUrl": MASKED, "botToken": MASKED, "headers": MASKED, "note": MASKED,
            }]}})
        );
        let mut text = json!("https://example.test/secret");
        mask_secrets(&mut text);
        assert_eq!(text, MASKED);
    }

    #[test]
    fn reads_legacy_nested_destinations_and_webhook_urls() {
        let rules = json!({"rules": {"destinations": [
            {"id": "one", "type": "slack", "webhookUrl": "https://example.test/hook"},
            {"id": "two", "enabled": false},
            {"id": "three", "url": "", "webhookUrl": "https://example.test/unused"},
        ]}});
        let destinations: Vec<_> = destinations(&rules).collect();
        assert_eq!(destinations.len(), 2);
        assert_eq!(destinations[0].kind, "slack");
        assert_eq!(destinations[0].url, Some("https://example.test/hook"));
        assert_eq!(destinations[1].url, None);
    }
}
