//! Every public route of the server, and whether it is written already.
//!
//! The list was taken from the code: [`CORE`] from the route registry of the Bun
//! app (`backend/bench/report-api-surface.ts`), [`AI`] from the routers of its AI
//! extension. The address `/trace-viewer` is new. Change `todo` to `done` together with the route. The tests below
//! compare the marks with the routes that are really registered.

pub enum Status {
    Done,
    Todo,
}

pub struct ListedRoute {
    /// An HTTP method, or `WS` for a WebSocket.
    pub method: &'static str,
    pub path: &'static str,
    pub status: Status,
}

const fn done(method: &'static str, path: &'static str) -> ListedRoute {
    ListedRoute {
        method,
        path,
        status: Status::Done,
    }
}

#[expect(dead_code, reason = "every listed route is written at the moment")]
const fn todo(method: &'static str, path: &'static str) -> ListedRoute {
    ListedRoute {
        method,
        path,
        status: Status::Todo,
    }
}

// The comments name the module in `domains/` that owns the routes.

#[rustfmt::skip]
pub const CORE: &[ListedRoute] = &[
    // health
    done("GET", "/healthz"),
    // auth
    done("POST", "/api/v1/auth/login"),
    done("POST", "/api/v1/auth/logout"),
    done("GET", "/api/v1/auth/session"),
    done("POST", "/api/v1/auth/session"),
    done("DELETE", "/api/v1/auth/session"),
    done("POST", "/auth/login"),
    done("POST", "/auth/logout"),
    // profile
    done("GET", "/api/v1/me"),
    done("POST", "/api/v1/me"),
    done("PUT", "/api/v1/me"),
    done("GET", "/api/v1/me/api-keys"),
    done("POST", "/api/v1/me/api-keys"),
    done("DELETE", "/api/v1/me/api-keys/{id}"),
    done("POST", "/api/v1/me/password"),
    done("GET", "/api/v1/profile"),
    done("PUT", "/api/v1/profile"),
    done("GET", "/api/v1/profile/"),
    done("PUT", "/api/v1/profile/"),
    done("GET", "/api/v1/profile/api-keys"),
    done("POST", "/api/v1/profile/api-keys"),
    done("DELETE", "/api/v1/profile/api-keys/{id}"),
    done("GET", "/profile"),
    done("PUT", "/profile"),
    done("GET", "/profile/api-keys"),
    done("POST", "/profile/api-keys"),
    done("DELETE", "/profile/api-keys/{id}"),
    // users
    done("GET", "/api/v1/users/"),
    done("POST", "/api/v1/users/"),
    done("PUT", "/api/v1/users/{id}"),
    done("DELETE", "/api/v1/users/{id}"),
    // projects
    done("GET", "/api/v1/projects/"),
    done("POST", "/api/v1/projects/"),
    done("PATCH", "/api/v1/projects/{projectId}"),
    done("DELETE", "/api/v1/projects/{projectId}"),
    done("GET", "/api/v1/projects/contract"),
    // members
    done("GET", "/api/v1/projects/{projectId}/members"),
    done("POST", "/api/v1/projects/{projectId}/members"),
    done("DELETE", "/api/v1/projects/{projectId}/members/{userId}"),
    done("GET", "/api/v1/projects/{projectId}/memberships"),
    done("POST", "/api/v1/projects/{projectId}/memberships"),
    done("DELETE", "/api/v1/projects/{projectId}/memberships/{userId}"),
    done("GET", "/api/v1/projects/access/users"),
    // runs
    done("GET", "/api/v1/projects/{projectId}/results/runs/{runId}"),
    done("GET", "/api/v1/projects/{projectId}/results/runs/{runId}/attachments/{attachmentId}"),
    done("GET", "/api/v1/projects/{projectId}/runs/"),
    done("POST", "/api/v1/projects/{projectId}/runs/"),
    done("GET", "/api/v1/projects/{projectId}/runs/{runId}"),
    done("GET", "/api/v1/projects/{projectId}/runs/{runId}/attachments/{attachmentId}"),
    done("POST", "/api/v1/projects/{projectId}/runs/{runId}/complete"),
    done("GET", "/api/v1/projects/{projectId}/runs/{runId}/results"),
    done("GET", "/api/v1/public/traces/{token}"),
    done("GET", "/api/v1/results/traces/{token}"),
    done("GET", "/api/v1/test-results/traces/{token}"),
    done("GET", "/playwright-trace-viewer"),
    done("GET", "/playwright-trace-viewer/{file}"),
    done("GET", "/playwright-trace-viewer/assets/{file}"),
    done("GET", "/test-results/run/{runId}"),
    done("GET", "/test-results/run/{runId}/attachments/{attachmentId}"),
    done("GET", "/test-results/traces/{token}"),
    done("GET", "/trace-viewer"),
    done("GET", "/trace-viewer/{file}"),
    done("GET", "/trace-viewer/assets/{file}"),
    // imports
    done("POST", "/allure-import/import"),
    done("POST", "/api/v1/projects/{projectId}/imports/allure-jobs"),
    done("POST", "/api/v1/projects/{projectId}/imports/allure/batch-files"),
    done("POST", "/api/v1/projects/{projectId}/imports/allure/ci-zip"),
    done("POST", "/api/v1/projects/{projectId}/imports/allure/files"),
    done("POST", "/api/v1/projects/{projectId}/imports/allure/path"),
    done("POST", "/upload/allure-results"),
    done("POST", "/upload/allure-results-from-path"),
    done("POST", "/upload/allure-results-multiple"),
    done("POST", "/upload/ci/allure-results"),
    // reruns
    done("GET", "/api/v1/projects/{projectId}/reruns/{rerunJobId}"),
    done("POST", "/api/v1/projects/{projectId}/reruns/{rerunJobId}/cancel"),
    done("POST", "/api/v1/projects/{projectId}/reruns/{rerunJobId}/status"),
    done("POST", "/api/v1/projects/{projectId}/runs/{runId}/rerun"),
    // test_case_ids
    done("GET", "/api/v1/projects/{projectId}/test-case-ids"),
    done("POST", "/api/v1/projects/{projectId}/test-case-ids/reservations"),
    // dashboards
    done("GET", "/api/v1/projects/{projectId}/dashboard-metrics"),
    done("GET", "/api/v1/projects/{projectId}/dashboard-metrics/meta"),
    done("GET", "/api/v1/projects/{projectId}/dashboard/meta"),
    done("GET", "/api/v1/projects/{projectId}/dashboard/metrics"),
    done("GET", "/api/v1/projects/{projectId}/dashboards/"),
    done("POST", "/api/v1/projects/{projectId}/dashboards/"),
    done("PUT", "/api/v1/projects/{projectId}/dashboards/{dashboardId}"),
    done("DELETE", "/api/v1/projects/{projectId}/dashboards/{dashboardId}"),
    // notifications
    done("GET", "/api/v1/notifications/contract"),
    done("GET", "/api/v1/projects/{projectId}/notification-deliveries"),
    done("GET", "/api/v1/projects/{projectId}/notification-rules"),
    done("PUT", "/api/v1/projects/{projectId}/notification-rules"),
    done("POST", "/api/v1/projects/{projectId}/notification-rules/test-delivery"),
    // settings
    done("GET", "/api/v1/settings/{key}"),
    done("POST", "/api/v1/settings/{key}"),
    done("PUT", "/api/v1/settings/{key}"),
    done("DELETE", "/api/v1/settings/{key}"),
    done("GET", "/api/v1/settings/branding/logo"),
    done("PUT", "/api/v1/settings/branding/logo"),
    done("GET", "/settings/{key}"),
    done("POST", "/settings/{key}"),
    done("DELETE", "/settings/{key}"),
    done("GET", "/settings/logo"),
    done("POST", "/settings/logo"),
    done("DELETE", "/settings/logo"),
    // storage
    done("GET", "/api/v1/system/storage/"),
    done("POST", "/api/v1/system/storage/connections"),
    done("POST", "/api/v1/system/storage/connections/{id}/activate"),
    done("POST", "/api/v1/system/storage/connections/{id}/check"),
    // platform_update
    done("POST", "/api/v1/platform-update/jobs"),
    done("GET", "/api/v1/platform-update/status"),
    // chat
    done("GET", "/api/v1/chat/conversations"),
    done("POST", "/api/v1/chat/conversations"),
    done("GET", "/api/v1/chat/conversations/{id}"),
    done("DELETE", "/api/v1/chat/conversations/{id}"),
    done("POST", "/api/v1/chat/conversations/{id}/message-streams"),
    done("GET", "/api/v1/chat/conversations/{id}/messages"),
    done("POST", "/api/v1/chat/conversations/{id}/messages"),
    done("PUT", "/api/v1/chat/conversations/{id}/title"),
    done("DELETE", "/api/v1/chat/messages/{messageId}"),
    done("GET", "/chat/conversations"),
    done("POST", "/chat/conversations"),
    done("GET", "/chat/conversations/{id}"),
    done("DELETE", "/chat/conversations/{id}"),
    done("GET", "/chat/conversations/{id}/messages"),
    done("POST", "/chat/conversations/{id}/messages"),
    done("POST", "/chat/conversations/{id}/messages/stream"),
    // mcp
    done("POST", "/api/v1/mcp/messages"),
    done("GET", "/api/v1/mcp/sse"),
    done("POST", "/mcp/message"),
    done("GET", "/mcp/sse"),
    // live
    done("WS", "/ws"),
    // ai_gateway
    done("GET", "/ai-analysis/capabilities"),
    done("GET", "/api/v1/ai/capabilities"),
    done("POST", "/ai-analysis/connectors/test"),
    done("GET", "/ai-analysis/connectors/types"),
    done("POST", "/ai-analysis/failures/analyze"),
    done("GET", "/ai-analysis/failures/stored/{resultId}"),
    done("GET", "/ai-analysis/index/catalog"),
    done("POST", "/ai-analysis/index/repositories"),
    done("POST", "/ai-analysis/llm/test-connection"),
    done("POST", "/ai-analysis/repositories/test-connection"),
    done("POST", "/ai-analysis/retrieve/benchmark"),
    done("GET", "/ai-analysis/retrieve/diagnostics"),
    done("POST", "/ai-analysis/retrieve/evidence"),
    done("POST", "/api/v1/ai/auto-index/jobs"),
    done("GET", "/api/v1/ai/auto-index/status"),
    done("POST", "/api/v1/ai/failure-analyses"),
    done("GET", "/api/v1/ai/failure-analyses/by-result/{resultId}"),
    done("POST", "/api/v1/projects/{projectId}/test-coverage/recommendation-jobs"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/summary"),
    done("POST", "/webhooks/azure-devops"),
    done("POST", "/webhooks/bitbucket"),
    done("POST", "/webhooks/generic"),
    done("POST", "/webhooks/github"),
    done("POST", "/webhooks/gitlab"),
];

#[rustfmt::skip]
pub const AI: &[ListedRoute] = &[
    // ai_failures
    done("GET", "/api/v1/ai-analysis/chat/{testResultId}"),
    done("POST", "/api/v1/ai-analysis/chat/{testResultId}"),
    done("DELETE", "/api/v1/ai-analysis/chat/message/{messageId}"),
    done("POST", "/api/v1/ai-analysis/failures/analyze"),
    done("GET", "/api/v1/ai-analysis/failures/stored/{resultId}"),
    // ai_retrieval
    done("POST", "/api/v1/ai/connectors/test-runs"),
    done("GET", "/api/v1/ai/connectors/types"),
    done("POST", "/api/v1/ai/evidence-searches"),
    done("GET", "/api/v1/ai/llm/test-connections"),
    done("POST", "/api/v1/ai/llm/test-connections"),
    done("POST", "/api/v1/ai/retrieval-benchmarks"),
    done("GET", "/api/v1/ai/retrieval-diagnostics"),
    // ai_index
    done("POST", "/api/v1/ai-analysis/auto-index/jobs"),
    done("GET", "/api/v1/ai-analysis/auto-index/status"),
    done("GET", "/api/v1/ai/auto-index/config"),
    done("PUT", "/api/v1/ai/auto-index/config"),
    done("POST", "/api/v1/ai/auto-index/webhook-secrets/regenerations"),
    done("GET", "/api/v1/ai/index-catalog"),
    done("GET", "/api/v1/ai/index-jobs"),
    done("POST", "/api/v1/ai/index-jobs"),
    done("POST", "/api/v1/ai/repositories/test-connections"),
    // ai_kb
    done("GET", "/api/v1/projects/{projectId}/kb/articles"),
    done("GET", "/api/v1/projects/{projectId}/kb/articles/{slug}"),
    done("GET", "/api/v1/projects/{projectId}/kb/categories"),
    done("POST", "/api/v1/projects/{projectId}/kb/generation-jobs"),
    done("GET", "/api/v1/projects/{projectId}/kb/status"),
    // ai_coverage
    done("POST", "/api/v1/ai-analysis/coverage/{projectId}/recommendation-jobs"),
    done("GET", "/api/v1/ai-analysis/coverage/{projectId}/summary"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/breakdown"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/gaps"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/inventory"),
    done("POST", "/api/v1/projects/{projectId}/test-coverage/inventory-jobs"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/modules"),
    done("POST", "/api/v1/projects/{projectId}/test-coverage/recommendation-jobs"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/recommendations"),
    done("GET", "/api/v1/projects/{projectId}/test-coverage/summary"),
    // ai_webhooks
    done("POST", "/api/v1/webhooks/azure-devops"),
    done("POST", "/api/v1/webhooks/bitbucket"),
    done("POST", "/api/v1/webhooks/generic"),
    done("POST", "/api/v1/webhooks/github"),
    done("POST", "/api/v1/webhooks/gitlab"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{app, config::Config, db, domains, state::ServerState};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use serde_json::Value;
    use std::collections::BTreeSet;
    use tower::ServiceExt;

    /// `/projects/` and `/projects` are one route.
    fn key(method: &str, path: &str) -> String {
        let path = if path == "/" {
            path
        } else {
            path.trim_end_matches('/')
        };
        format!("{method} {path}")
    }

    fn listed() -> impl Iterator<Item = &'static ListedRoute> {
        CORE.iter().chain(AI)
    }

    fn marked_done() -> BTreeSet<String> {
        listed()
            .filter(|route| matches!(route.status, Status::Done))
            .map(|route| key(route.method, route.path))
            .collect()
    }

    #[test]
    fn the_list_is_complete_and_has_no_duplicates() {
        for (routes, count) in [(CORE, 155), (AI, 41)] {
            let unique: BTreeSet<_> = routes.iter().map(|r| (r.method, r.path)).collect();
            assert_eq!((routes.len(), unique.len()), (count, count));
        }
    }

    #[test]
    fn marks_match_the_registered_routes() {
        let registered: BTreeSet<String> = domains::routes()
            .registered()
            .iter()
            .map(|(method, path)| key(method.as_str(), path))
            .collect();
        let done = marked_done();
        let unlisted: Vec<_> = registered.difference(&done).collect();
        let missing: Vec<_> = done.difference(&registered).collect();
        assert!(
            unlisted.is_empty(),
            "registered but not marked done: {unlisted:?}"
        );
        assert!(
            missing.is_empty(),
            "marked done but not registered: {missing:?}"
        );
    }

    /// One router must hold every listed path, also the ones that different
    /// domains will add. A conflict of parameter names panics here.
    #[test]
    fn the_listed_paths_fit_into_one_router() {
        let paths: BTreeSet<&str> = listed().map(|route| route.path).collect();
        let _: axum::Router = paths
            .into_iter()
            .filter(|path| *path == "/" || !path.ends_with('/'))
            .fold(axum::Router::new(), |router, path| {
                router.route(path, axum::routing::any(async || ()))
            });
    }

    /// Asks the real router, so a mark cannot hide a wrong path or method. No
    /// database is needed: without a token a request stops before any query.
    #[tokio::test]
    async fn the_router_serves_exactly_the_routes_marked_done() {
        let config = Config::from_lookup(|name| {
            let value = match name {
                "DATABASE_URL" => "postgresql://nobody@127.0.0.1:1/none",
                "JWT_SECRET" => "synthetic",
                "NODE_ENV" => "test",
                _ => return None,
            };
            Some(value.to_owned())
        })
        .unwrap();
        let pool = db::create_pool(&config.database).unwrap();
        let app = app(domains::routes(), ServerState::new(config, pool));

        let done = marked_done();
        for route in listed().filter(|route| route.method != "WS") {
            let path = route.path.replace(['{', '}'], "");
            let request = Request::builder()
                .method(route.method)
                .uri(&path)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1 << 16).await.unwrap();
            // Files and redirects are not JSON.
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            let served = !(status == StatusCode::NOT_FOUND && body["error"]["code"] == "NOT_FOUND");
            let expected = done.contains(&key(route.method, route.path));
            assert_eq!(served, expected, "{} {path}: {status} {body}", route.method);
            assert!(!status.is_server_error(), "{} {path}: {body}", route.method);
        }
    }
}
