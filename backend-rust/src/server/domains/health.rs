//! Liveness probe.

use crate::server::{
    http::{Reply, ok},
    routes::Routes,
};
use serde_json::json;

pub fn routes() -> Routes {
    Routes::default().get("/healthz", healthz)
}

async fn healthz() -> Reply {
    ok(json!({"runtime": "rust", "service": "backend", "status": "ok"}))
}

#[cfg(test)]
mod tests {
    use crate::server::testing::TestServer;
    use serde_json::Value;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_overlong_address_is_refused_before_anything_else() {
        let server = TestServer::start().await;
        for path in [
            format!("/healthz?{}", "a".repeat(9000)),
            format!("/api/v1/me/{}", "a".repeat(9000)),
        ] {
            let refused = server.refusal("GET", &path, "", Value::Null).await;
            assert_eq!(refused, "414 URI_TOO_LONG");
        }
        let longest = format!("/healthz?{}", "a".repeat(8000));
        server.data("GET", &longest, "", Value::Null).await;
    }
}
