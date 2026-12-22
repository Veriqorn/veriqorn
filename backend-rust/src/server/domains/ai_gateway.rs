//! What the AI features offer, and tests of their outgoing connections.

use crate::server::{
    ai::{
        connectors, read_setting,
        secrets::{self, LLM_CONNECTION, Sealer},
        still_admin,
    },
    auth::{AdminUser, CurrentUser},
    error::HttpError,
    http::{JsonBody, Reply, ok},
    llm::{self, LlmConfig},
    routes::Routes,
    state::ServerState,
};
use axum::{extract::State, http::Method};
use serde_json::{Value, json};

pub fn routes() -> Routes {
    const CAPABILITIES: &str = "/api/v1/ai/capabilities";
    const LLM_TEST: &str = "/api/v1/ai/llm/test-connections";
    const TYPES: &str = "/api/v1/ai/connectors/types";
    const CONNECTOR_TEST: &str = "/api/v1/ai/connectors/test-runs";
    Routes::default()
        .get(CAPABILITIES, capabilities)
        .get(LLM_TEST, test_stored_llm)
        .post(LLM_TEST, test_llm)
        .get(TYPES, connector_types)
        .post(CONNECTOR_TEST, test_connector)
        .legacy(
            Method::GET,
            "/ai-analysis/capabilities",
            CAPABILITIES,
            capabilities,
        )
        .legacy(
            Method::POST,
            "/ai-analysis/llm/test-connection",
            LLM_TEST,
            test_llm,
        )
        .legacy(
            Method::GET,
            "/ai-analysis/connectors/types",
            TYPES,
            connector_types,
        )
        .legacy(
            Method::POST,
            "/ai-analysis/connectors/test",
            CONNECTOR_TEST,
            test_connector,
        )
}

/// Every feature is open to every installation. The shape is that of Bun, which
/// also reported a licence.
async fn capabilities(_: CurrentUser) -> Reply {
    let enabled = json!({"enabled": true});
    ok(json!({"features": {
        "analysis": enabled,
        "indexing": enabled,
        "retrieval": enabled,
        "kibanaConnector": enabled,
        "sentryConnector": enabled,
        "grafanaConnector": enabled,
    }}))
}

async fn test_stored_llm(
    _: AdminUser,
    State(state): State<ServerState>,
) -> Result<Reply, HttpError> {
    let config = llm::load_config(&state).await?;
    Ok(ok(llm::test(&state, config.as_ref()).await))
}

/// Tests a connection that is not saved yet. Without a key, it uses the stored
/// key of the same provider and address.
async fn test_llm(
    AdminUser(admin): AdminUser,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    still_admin(&state, &admin).await?;
    let mut entry = body.as_object().cloned().unwrap_or_default();
    let key = entry.get("apiKey").and_then(Value::as_str);
    if key.is_none_or(|key| key.trim().is_empty())
        && let Some(raw) = read_setting(&state, LLM_CONNECTION).await?
    {
        let stored = Sealer::new(&state).reveal(LLM_CONNECTION, &raw)?;
        if let Some(stored) = stored.into_iter().next()
            && secrets::destination(&stored) == secrets::destination(&entry)
            && let Some(key) = stored.get("apiKey")
        {
            entry.insert("apiKey".into(), key.clone());
        }
    }
    let config = LlmConfig::parse(&entry);
    Ok(ok(llm::test(&state, config.as_ref()).await))
}

async fn connector_types(_: CurrentUser) -> Reply {
    ok(json!([
        {"type": "sentry", "name": "Sentry", "description": "Error tracking and issue context"},
        {"type": "kibana", "name": "Kibana", "description": "Log search and discovery context"},
        {"type": "grafana", "name": "Grafana", "description": "Metrics, alerts, and dashboard context"},
    ]))
}

async fn test_connector(
    AdminUser(admin): AdminUser,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let invalid = |message: &'static str| HttpError::bad_request("CONNECTOR_VALIDATION", message);
    let text = |name: &str| body[name].as_str().unwrap_or_default().trim();
    let kind = connectors::KINDS
        .into_iter()
        .find(|kind| *kind == text("type"))
        .ok_or_else(|| invalid("type must be one of: kibana, sentry, grafana"))?;
    if text("url").is_empty() {
        return Err(invalid("Connector URL is required"));
    }
    still_admin(&state, &admin).await?;
    let result: Value = connectors::test(&state, kind, text("url"), text("authToken")).await?;
    Ok(ok(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::{AiServer, Stub};

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn connections_are_tested_with_the_stored_credentials() {
        const LLM: &str = "/api/v1/ai/llm/test-connections";
        const CONNECTOR: &str = "/api/v1/ai/connectors/test-runs";
        let stub = Stub::start(|request| match request.header("authorization") {
            "Bearer synthetic-key" => {
                let choice = json!({"message": {"content": "pong"}});
                (200, json!({"choices": [choice]}).to_string())
            }
            "ApiKey synthetic-token" => (204, String::new()),
            _ => (403, String::new()),
        })
        .await;
        let ai = AiServer::start(&[&stub], &[]).await;
        let (_, user) = ai.server.user(&ai.admin, "user@example.test").await;

        let path = "/api/v1/ai/capabilities";
        let shown = ai.server.data("GET", path, &user, Value::Null).await;
        assert_eq!(shown["features"]["retrieval"], json!({"enabled": true}));
        assert_eq!(shown.as_object().unwrap().len(), 1);
        let path = "/ai-analysis/connectors/types";
        let types = ai.server.data("GET", path, &user, Value::Null).await;
        assert_eq!(types[1]["type"], "kibana");
        for (method, path) in [("GET", LLM), ("POST", LLM), ("POST", CONNECTOR)] {
            let refused = ai.server.refusal(method, path, &user, json!({})).await;
            assert_eq!(refused, "403 ADMIN_REQUIRED", "{method} {path}");
        }

        let report = ai.get(LLM).await;
        assert_eq!(report["success"], false);
        let mut connection = json!({
            "provider": "custom", "model": "m", "apiKey": "synthetic-key", "baseUrl": stub.origin
        });
        ai.save("aiLlmConnection", connection.clone()).await;
        let report = ai.get(LLM).await;
        assert_eq!(report["success"], true, "{report}");
        assert_eq!(
            report["message"],
            "Connection successful. Response: \"pong\""
        );
        assert_eq!(
            (&report["model"], &report["provider"]),
            (&json!("m"), &json!("custom"))
        );
        // A form without the key means the stored one, but only for its server.
        connection["apiKey"] = "".into();
        connection["model"] = "other".into();
        let old = "/ai-analysis/llm/test-connection";
        assert_eq!(ai.post(old, connection.clone()).await["success"], true);
        connection["baseUrl"] = format!("{}/other", stub.origin).into();
        let report = ai.post(LLM, connection).await;
        assert_eq!(report["success"], false);
        assert_eq!(stub.received().last().unwrap().header("authorization"), "");

        let connector = json!({
            "type": "kibana", "url": stub.origin, "authToken": "synthetic-token"
        });
        ai.save("aiConnectors", json!([connector])).await;
        let body = json!({"type": "kibana", "url": format!("{}/", stub.origin)});
        let report = ai.post(CONNECTOR, body).await;
        assert_eq!(report["success"], true, "{report}");
        assert_eq!(report["message"], "Connector kibana reachable (HTTP 204).");
        let body = json!({"type": "sentry", "url": stub.origin});
        let report = ai.post(CONNECTOR, body).await;
        assert_eq!(report["message"], "Connector sentry returned HTTP 403");
        for (body, code) in [
            (json!({"type": "x", "url": "y"}), "400 CONNECTOR_VALIDATION"),
            (json!({"type": "sentry"}), "400 CONNECTOR_VALIDATION"),
            (
                json!({"type": "sentry", "url": "https://other.example.test"}),
                "403 OUTBOUND_HOST_NOT_ALLOWED",
            ),
        ] {
            let refused = ai.server.refusal("POST", CONNECTOR, &ai.admin, body).await;
            assert_eq!(refused, code);
        }
    }
}
