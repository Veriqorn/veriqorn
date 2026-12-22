//! Searches in the source index of the system project, for administrators.

use crate::server::{
    ai::{
        search::{self, Query},
        to_fixed,
    },
    auth::{AdminUser, project::DEFAULT_PROJECT_ID},
    error::HttpError,
    http::{JsonBody, Reply, ok},
    routes::Routes,
    state::ServerState,
};
use axum::{
    extract::{Request, State},
    http::Method,
};
use serde_json::{Value, json};
use std::time::Instant;

const MAX_BENCHMARK_QUERIES: usize = 50;

pub fn routes() -> Routes {
    const SEARCH: &str = "/api/v1/ai/evidence-searches";
    const DIAGNOSTICS: &str = "/api/v1/ai/retrieval-diagnostics";
    const BENCHMARK: &str = "/api/v1/ai/retrieval-benchmarks";
    Routes::default()
        .post(SEARCH, evidence)
        .get(DIAGNOSTICS, diagnostics)
        .post(BENCHMARK, benchmark)
        .legacy(
            Method::POST,
            "/ai-analysis/retrieve/evidence",
            SEARCH,
            evidence,
        )
        .legacy(
            Method::GET,
            "/ai-analysis/retrieve/diagnostics",
            DIAGNOSTICS,
            diagnostics,
        )
        .legacy(
            Method::POST,
            "/ai-analysis/retrieve/benchmark",
            BENCHMARK,
            benchmark,
        )
}

fn texts(value: &Value) -> Vec<String> {
    let values = value.as_array().into_iter().flatten();
    let texts = values.filter_map(Value::as_str).map(str::to_owned);
    texts.take(200).collect()
}

/// A count from a request. It is limited where it is used.
fn count(value: &Value) -> Option<usize> {
    value.as_f64().map(|count| count as usize)
}

async fn evidence(
    _: AdminUser,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let query = Query {
        text: body["query"].as_str().unwrap_or_default().to_owned(),
        top_k: count(&body["topK"]),
        path_prefixes: texts(&body["filePathPrefixes"]),
        path_hints: texts(&body["pathHints"]),
        symbol_hints: texts(&body["symbolHints"]),
        repositories: Vec::new(),
    };
    let found = search::search(&state, DEFAULT_PROJECT_ID, query).await?;
    Ok(ok(found.to_json()))
}

async fn diagnostics(_: AdminUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    Ok(ok(search::diagnostics(&state).await?))
}

async fn benchmark(
    _: AdminUser,
    State(state): State<ServerState>,
    request: Request,
) -> Result<Reply, HttpError> {
    let body = JsonBody::optional(request, &state).await?;
    let body = body.unwrap_or_default();
    let mut queries = texts(&body["queries"]);
    if queries.is_empty() {
        queries = [
            "authentication",
            "error handling",
            "database migration",
            "project access control",
            "file upload",
        ]
        .map(str::to_owned)
        .to_vec();
    }
    let limit = count(&body["maxCases"]).unwrap_or(MAX_BENCHMARK_QUERIES);
    queries.truncate(limit.clamp(1, MAX_BENCHMARK_QUERIES));
    let mut cases = Vec::new();
    let mut total = 0;
    for text in queries {
        let started = Instant::now();
        let query = Query {
            text: text.clone(),
            top_k: Some(5),
            ..Query::default()
        };
        let found = search::search(&state, DEFAULT_PROJECT_ID, query).await?;
        let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        total += latency;
        cases.push(json!({
            "query": text, "latencyMs": latency, "resultCount": found.items.len()
        }));
    }
    let average = to_fixed(total as f64 / cases.len().max(1) as f64, 1);
    Ok(ok(json!({"cases": cases, "averageLatencyMs": average})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::{AiServer, Directory};

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn administrators_search_the_index_of_the_default_project() {
        const SEARCH: &str = "/api/v1/ai/evidence-searches";
        let directory = Directory::new();
        directory.write(
            "src/cart.ts",
            "// cart\nexport function applyDiscount(cart) {\n  return cart.total;\n}\n",
        );
        directory.write("docs/cart.md", "The cart calls applyDiscount\n");
        let ai = AiServer::start(&[], &[&directory]).await;
        let empty = ai.post(SEARCH, json!({"query": "applyDiscount"})).await;
        assert_eq!(empty["items"], json!([]));
        ai.index("default", &[("app", &directory)]).await;

        let found = ai.post(SEARCH, json!({"query": "applyDiscount"})).await;
        let items = found["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "{found}");
        let query = json!({
            "query": "applyDiscount", "topK": 5, "filePathPrefixes": ["src/"],
            "symbolHints": ["applyDiscount"], "pathHints": ["src/cart.ts"]
        });
        let found = ai.post("/ai-analysis/retrieve/evidence", query).await;
        assert_eq!(found["items"].as_array().unwrap().len(), 1);
        let item = &found["items"][0];
        assert_eq!(item["filePath"], "src/cart.ts");
        assert!(
            item["snippet"]
                .as_str()
                .unwrap()
                .contains("return cart.total")
        );

        let shown = ai.get("/api/v1/ai/retrieval-diagnostics").await;
        assert_eq!(
            (&shown["searches"], &shown["chunksInMemory"]),
            (&json!(3), &json!(2))
        );
        assert!(shown["lastGeneratedAt"].is_string());
        let path = "/api/v1/ai/retrieval-benchmarks";
        let report = ai
            .post(path, json!({"queries": ["cart", "none"], "maxCases": 9}))
            .await;
        assert_eq!(report["cases"][0]["resultCount"], 2);
        assert_eq!(report["cases"][1]["resultCount"], 0);
        assert_eq!(
            ai.post(path, Value::Null).await["cases"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        let user = ai
            .member("user@example.test", "default", "maintainer")
            .await;
        let refused = ai.server.refusal("POST", SEARCH, &user, json!({})).await;
        assert_eq!(refused, "403 ADMIN_REQUIRED");
    }
}
