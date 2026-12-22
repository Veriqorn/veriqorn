//! Internal sidecar: loopback-only endpoints that the Bun backend calls.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};
use tokio_postgres::{Client, Statement};

use crate::{
    accounts, ai_results, allure, api_keys, chat, coverage_reads, failure_synthesis, index_catalog,
    index_chunks, index_doc_frequency, index_job_queue, index_job_shadow, index_path_hints,
    index_tokens, kb_reads, member_reads, member_writes, notifications, postgres_transport,
    project_reads, project_writes, rerun_jobs, result_writes, retrieval_path_hints,
    retrieval_score, retrieval_symbol_hints,
    run_reads::{self, RunFilter},
    run_results, run_writes, session_jwt, session_users, settings_reads, test_case_ids,
};

#[derive(Clone)]
pub(crate) struct ComputeState {
    pub(crate) token: Arc<str>,
}

pub(crate) fn compute_routes() -> Router<ComputeState> {
    Router::new()
        .route(
            "/internal/v1/ai/failure-synthesis",
            post(failure_synthesis::synthesize),
        )
        .route(
            "/internal/v1/ai/parse-failure-reply",
            post(failure_synthesis::parse_provider_reply),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}/results/{result_id}/ai/failure-prompt",
            post(failure_synthesis::build_prompt).layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/ai/index-chunks",
            post(index_chunks::split).layer(axum::extract::DefaultBodyLimit::max(256 * 1024)),
        )
        .route(
            "/internal/v1/ai/index-tokens",
            post(index_tokens::tokenize_chunks),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-job-transition",
            post(index_job_shadow::reduce_transition)
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/retrieval-score",
            post(retrieval_score::score).layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-scalars",
            post(allure::normalize),
        )
        .route(
            "/internal/v1/projects/{project_id}/notification-message",
            post(notifications::compose_message),
        )
        .route(
            "/internal/v1/projects/{project_id}/notification-event",
            post(notifications::select_event),
        )
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) db: Arc<Client>,
    pub(crate) writer: Option<Arc<Client>>,
    /// A second connection of the same role, for writes of several statements.
    pub(crate) transaction_writer: Option<Arc<tokio::sync::Mutex<Client>>>,
    pub(crate) run_read_statement: Arc<Statement>,
    pub(crate) run_stats_statement: Arc<Statement>,
    pub(crate) run_list_statements: Arc<std::collections::HashMap<String, Statement>>,
    pub(crate) read_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) token: Arc<str>,
    pub(crate) session_policy: Option<Arc<session_jwt::SessionPolicy>>,
    pub(crate) session_signing_enabled: bool,
    pub(crate) index_job_leases_enabled: bool,
    pub(crate) index_job_terminal_enabled: bool,
    pub(crate) index_catalog_pair_enabled: bool,
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: String,
}

pub(crate) struct ApiError(
    pub(crate) StatusCode,
    pub(crate) &'static str,
    pub(crate) String,
);

pub(crate) fn require_internal_token(token: &str, headers: &HeaderMap) -> Result<(), ApiError> {
    let expected = format!("Bearer {token}");
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(ErrorBody {
                error: ErrorDetail {
                    code: self.1,
                    message: self.2,
                },
            }),
        )
            .into_response()
    }
}

pub(crate) fn parse_run_id(value: &str) -> Option<i32> {
    let parsed = value.parse::<i32>().ok()?;
    (parsed.to_string() == value).then_some(parsed)
}

/// Resolves the writer connection string, treating an empty value as absent.
///
/// The session policy already ignores its own empty values. Compose cannot
/// leave a key out conditionally, so an overlay that offers the writer as an
/// option has to pass an empty string when it is unused, and connecting to ""
/// would fail startup rather than leave the reader running without a writer.
fn writer_url(value: Option<&str>) -> Option<&str> {
    value.filter(|url| !url.trim().is_empty())
}

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

async fn get_runs(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".to_string(),
        ));
    }

    let page = query
        .get("page")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(10);
    if page <= 0 || !(1..=100).contains(&limit) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RUN_VALIDATION",
            "Invalid pagination".to_string(),
        ));
    }
    let offset = page
        .checked_sub(1)
        .and_then(|value| value.checked_mul(limit))
        .ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "RUN_VALIDATION",
                "Invalid pagination".to_string(),
            )
        })?;
    let status = query
        .get("status")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    if !status.is_empty() && !["completed", "failed", "running"].contains(&status.as_str()) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RUN_VALIDATION",
            "Invalid run status".to_string(),
        ));
    }
    let search = query
        .get("search")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default();
    let date_from = query.get("dateFrom").cloned().unwrap_or_default();
    let date_to = query.get("dateTo").cloned().unwrap_or_default();
    let sort_by = query
        .get("sortBy")
        .map(String::as_str)
        .filter(|value| run_reads::SORT_FIELDS.contains(value))
        .unwrap_or("startTime");
    let sort_order = if query.get("sortOrder").is_some_and(|value| value == "asc") {
        "asc"
    } else {
        "desc"
    };

    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".to_string(),
        )
    })?;
    let filter = RunFilter {
        status: &status,
        search: &search,
        branch: "",
        date_from: &date_from,
        date_to: &date_to,
        page,
        limit,
        offset,
    };
    let statement = state
        .run_list_statements
        .get(&format!("{sort_by}:{sort_order}"))
        .expect("sort key validated");
    let runs = run_reads::fetch_runs(&*state.db, statement, &project_id, &filter)
        .await
        .map_err(|error| {
            eprintln!("Run list query failed: {error}");
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to list test runs".to_string(),
            )
        })?;
    Ok(Json(runs))
}
async fn get_run(
    State(state): State<AppState>,
    Path((project_id, requested_run_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".to_string(),
        ));
    }

    let run_id = parse_run_id(&requested_run_id).ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "RUN_VALIDATION",
            "Invalid run id".to_string(),
        )
    })?;

    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".to_string(),
        )
    })?;
    run_reads::fetch_run(
        &*state.db,
        state.run_read_statement.as_ref(),
        state.run_stats_statement.as_ref(),
        &project_id,
        run_id,
    )
    .await
    .map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Unable to read the test run".to_string(),
        )
    })?
    .map(Json)
    .ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            format!("Test run not found: {requested_run_id}"),
        )
    })
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let database_url = env::var("RUST_READONLY_DATABASE_URL")
        .map_err(|_| "RUST_READONLY_DATABASE_URL must be configured")?;
    let database_tls = env::var_os("RUST_POSTGRES_CA_FILE")
        .map(|path| postgres_transport::PostgresTls::from_ca_file(std::path::Path::new(&path)))
        .transpose()?;
    let token = env::var("RUST_RUNS_TOKEN").map_err(|_| "RUST_RUNS_TOKEN must be configured")?;
    if token.len() < 32 {
        return Err("RUST_RUNS_TOKEN must contain at least 32 bytes".into());
    }
    let session_policy = match (
        env::var("RUST_SESSION_JWT_SECRET"),
        env::var("RUST_SESSION_JWT_ISSUER"),
        env::var("RUST_SESSION_JWT_AUDIENCE"),
    ) {
        (Ok(secret), Ok(issuer), Ok(audience))
            if !secret.is_empty() && !issuer.is_empty() && !audience.is_empty() =>
        {
            Some(Arc::new(session_jwt::SessionPolicy::new(
                &secret, issuer, audience,
            )))
        }
        _ => None,
    };

    // This slice is deliberately loopback-only. Production wiring must preserve
    // authorization in Bun and use a separately scoped, read-only database role.
    let bind_address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7801);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let db = postgres_transport::connect(
        &database_url,
        database_tls.as_ref(),
        "Reader",
        Some(shutdown_tx),
    )
    .await?;
    db.batch_execute("SET default_transaction_read_only = on; SET statement_timeout = '400ms';")
        .await?;
    let (writer, transaction_writer) =
        match writer_url(env::var("RUST_WRITER_DATABASE_URL").ok().as_deref()) {
            Some(url) => {
                let connect =
                    || postgres_transport::connect(url, database_tls.as_ref(), "Writer", None);
                (
                    Some(Arc::new(connect().await?)),
                    Some(Arc::new(tokio::sync::Mutex::new(connect().await?))),
                )
            }
            None => (None, None),
        };
    let run_read_statement = Arc::new(db.prepare(run_reads::RUN_SQL).await?);
    let run_stats_statement = Arc::new(db.prepare(run_reads::RUN_STATS_SQL).await?);
    let mut run_list_statements = std::collections::HashMap::new();
    for sort_by in run_reads::SORT_FIELDS {
        for sort_order in ["asc", "desc"] {
            let sql = run_reads::run_list_sql(sort_by, sort_order == "asc");
            let statement = db.prepare(&sql).await?;
            run_list_statements.insert(format!("{sort_by}:{sort_order}"), statement);
        }
    }
    let run_list_statements = Arc::new(run_list_statements);

    let app = Router::new()
        .merge(compute_routes().with_state(ComputeState {
            token: Arc::from(token.clone()),
        }))
        .route(
            "/internal/v1/projects/{project_id}/ai/index-jobs",
            post(index_job_queue::enqueue)
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-jobs/{job_id}",
            get(index_job_queue::get_enqueued),
        )
        .route("/internal/v1/projects/{project_id}/ai/index-jobs/{job_id}/claim", post(index_job_queue::claim))
        .route("/internal/v1/projects/{project_id}/ai/index-jobs/{job_id}/renew", post(index_job_queue::renew))
        .route("/internal/v1/projects/{project_id}/ai/index-jobs/{job_id}/release", post(index_job_queue::release))
        .route(
            "/internal/v1/projects/{project_id}/ai/index-jobs/{job_id}/terminal",
            get(index_job_queue::get_terminal).post(index_job_queue::finalize)
                .layer(axum::extract::DefaultBodyLimit::max(index_job_queue::MAX_TERMINAL_BODY_BYTES)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-job-state",
            post(index_job_shadow::persist_transition)
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/notification-rules",
            get(notifications::get_rules).put(notifications::set_rules),
        )
        .route(
            "/internal/v1/projects/{project_id}/notification-deliveries",
            get(notifications::list_history).post(notifications::create_delivery),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-results",
            post(result_writes::create_result),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-steps",
            post(result_writes::create_step),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-attachment-references",
            post(result_writes::create_attachment_reference),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-merge-delete",
            post(result_writes::delete_merge_results),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-result-attachments",
            post(result_writes::create_result_attachment).layer(axum::extract::DefaultBodyLimit::max(
                result_writes::RESULT_ATTACHMENT_REQUEST_MAX_BYTES,
            )),
        )
        .route(
            "/internal/v1/projects/{project_id}/allure-object-metadata",
            post(result_writes::update_object_metadata),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}/allure-attachment-content/{storage_mode}/{attachment_id}",
            post(result_writes::update_inline_content).layer(axum::extract::DefaultBodyLimit::max(
                result_writes::INLINE_ATTACHMENT_MAX_BYTES,
            )),
        )
        .route(
            "/internal/v1/projects/{project_id}/reruns",
            post(rerun_jobs::create_job),
        )
        .route(
            "/internal/v1/projects/{project_id}/reruns/{job_id}",
            get(rerun_jobs::get_job),
        )
        .route(
            "/internal/v1/projects/{project_id}/reruns/{job_id}/status",
            post(rerun_jobs::update_status),
        )
        .route(
            "/internal/v1/projects/{project}/reruns/{job}/dispatch-result",
            post(rerun_jobs::finalize_dispatch),
        )
        .route(
            "/internal/v1/projects/{project_id}/reruns/{job_id}/cancel",
            post(rerun_jobs::cancel_job),
        )
        .route(
            "/internal/v1/projects/{project_id}/test-case-ids/observations",
            post(test_case_ids::observe_test_case_id),
        )
        .route(
            "/internal/v1/projects/{project_id}/test-case-ids/reservations",
            post(test_case_ids::reserve_test_case_id),
        )
        .route(
            "/internal/v1/projects/{project_id}/test-case-ids",
            get(test_case_ids::get_test_case_ids),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}/results-snapshot",
            get(run_results::get_snapshot),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}/attachments/{attachment_id}",
            get(run_results::get_attachment),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}/failure-analyses/{result_id}",
            get(ai_results::latest_failure_analysis).post(ai_results::save_failure_analysis),
        )
        .route("/internal/v1/auth/session-user", post(session_users::lookup))
        .route("/internal/v1/auth/verify-session", post(session_jwt::verify_session))
        .route("/internal/v1/auth/issue-session", post(session_jwt::issue_session))
        .route("/internal/v1/auth/api-key-user", post(session_users::lookup_api_key))
        .route("/internal/v1/auth/api-key-use", post(session_users::touch_api_key))
        .route("/internal/v1/projects/{project_id}/access", post(session_users::project_access))
        .route("/internal/v1/chat/{action}", post(chat::execute))
        .route("/internal/v1/projects/list", post(project_reads::list))
        .route("/internal/v1/projects/create", post(project_writes::create))
        .route("/internal/v1/projects/{project_id}/details", post(project_writes::update_details))
        .route("/internal/v1/projects/{project_id}/default", post(project_writes::set_project_default))
        .route("/internal/v1/projects/{project_id}/archive", post(project_writes::archive_project))
        .route("/internal/v1/projects/{project_id}/permanent-delete", post(project_writes::delete_permanently))
        .route("/internal/v1/projects/{project_id}/kb/articles", post(kb_reads::list_articles))
        .route("/internal/v1/projects/{project_id}/kb/articles/{slug}", post(kb_reads::get_article))
        .route("/internal/v1/projects/{project_id}/kb/categories", post(kb_reads::list_categories))
        .route("/internal/v1/projects/{project_id}/kb/status-snapshot", post(kb_reads::get_status_snapshot))
        .route("/internal/v1/projects/{project_id}/kb/generation-job", post(kb_reads::get_generation_job))
        .route(
            "/internal/v1/projects/{project_id}/test-coverage/inventory",
            post(coverage_reads::get_inventory)
                .put(coverage_reads::set_inventory)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/test-coverage/inventory/rebuild",
            post(coverage_reads::rebuild_inventory)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/test-coverage/recommendations",
            post(coverage_reads::get_recommendations)
                .put(coverage_reads::set_recommendations)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-catalog/{kind}",
            get(index_catalog::read)
                .put(index_catalog::write)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-catalog-pair",
            get(index_catalog::read_pair),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-doc-frequency",
            post(index_doc_frequency::compute_route)
                .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/index-path-hints",
            post(index_path_hints::score)
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/retrieval-path-hints",
            post(retrieval_path_hints::score)
                .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/internal/v1/projects/{project_id}/ai/retrieval-symbol-hints",
            post(retrieval_symbol_hints::score)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/internal/v1/projects/{project_id}/test-coverage/summary-aggregate", post(coverage_reads::get_summary_aggregate))
        .route("/internal/v1/projects/{project_id}/test-coverage/breakdown", post(coverage_reads::get_breakdown))
        .route("/internal/v1/projects/{project_id}/test-coverage/module-aggregates", post(coverage_reads::get_module_aggregates))
        .route("/internal/v1/projects/{project_id}/test-coverage/gaps", post(coverage_reads::get_gaps))
        .route("/internal/v1/projects/user-access", post(member_reads::list_user_access))
        .route("/internal/v1/settings/branding-logo", get(settings_reads::get_branding_logo))
        .route("/internal/v1/projects/{project_id}/memberships", get(member_reads::list).post(member_writes::assign))
        .route("/internal/v1/projects/{project_id}/membership-revocations", post(member_writes::remove))
        .route("/internal/v1/auth/project-subscriptions", post(session_users::subscribed_projects))
        .route("/internal/v1/auth/users/{user_id}/api-keys", get(api_keys::list).post(api_keys::create))
        .route("/internal/v1/auth/users/{user_id}/api-keys/{key_id}", delete(api_keys::revoke))
        .route("/internal/v1/auth/users/{user_id}/revoke-sessions", post(accounts::revoke_sessions))
        .route("/internal/v1/auth/users/{user_id}/profile", post(accounts::update_profile))
        .route("/internal/v1/auth/users/{user_id}/password-hash", post(accounts::update_password_hash))
        .route(
            "/internal/v1/projects/{project_id}/runs",
            get(get_runs).post(run_writes::create_run),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}/finish",
            post(run_writes::finish_run),
        )
        .route(
            "/internal/v1/projects/{project_id}/runs/{run_id}",
            get(get_run),
        )
        .with_state(AppState {
            session_policy,
            session_signing_enabled: env::var("RUST_SESSION_JWT_ISSUE_ENABLED").as_deref() == Ok("true"),
            index_job_leases_enabled: index_job_queue::leases_enabled(env::var("RUST_AI_INDEX_JOB_LEASES_ENABLED").ok().as_deref()),
            index_job_terminal_enabled: env::var("RUST_AI_INDEX_JOB_TERMINAL_ENABLED").as_deref() == Ok("true"),
            index_catalog_pair_enabled: env::var("RUST_AI_INDEX_CATALOG_PAIR_READ_ENABLED").as_deref() == Ok("true"),
            db: Arc::new(db),
            writer,
            transaction_writer,
            run_read_statement,
            run_stats_statement,
            run_list_statements,
            read_slots: Arc::new(tokio::sync::Semaphore::new(8)),
            token: Arc::from(token),
        });

    let listener = tokio::net::TcpListener::bind(bind_address).await?;
    eprintln!("Rust run reader listening on {bind_address}");
    let shutdown = async move {
        let mut receiver = shutdown_rx;
        let _ = receiver.changed().await;
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Err("PostgreSQL connection stopped; Rust run reader shut down".into())
}

#[cfg(test)]
mod tests {
    use super::{parse_run_id, writer_url};

    #[test]
    fn an_empty_writer_url_leaves_the_reader_without_a_writer() {
        assert_eq!(writer_url(None), None);
        assert_eq!(writer_url(Some("")), None);
        assert_eq!(writer_url(Some("   ")), None);
        assert_eq!(writer_url(Some("\t\n")), None);
        assert_eq!(
            writer_url(Some("postgres://vqwriter@postgres:5432/db?sslmode=require")),
            Some("postgres://vqwriter@postgres:5432/db?sslmode=require")
        );
    }

    #[test]
    fn accepts_only_canonical_integer_ids_from_the_authorized_caller() {
        assert_eq!(parse_run_id("77"), Some(77));
        assert_eq!(parse_run_id("-11"), Some(-11));
        assert_eq!(parse_run_id("0"), Some(0));
        assert_eq!(parse_run_id("+77"), None);
        assert_eq!(parse_run_id("0077"), None);
        assert_eq!(parse_run_id("-0"), None);
        assert_eq!(parse_run_id("77tail"), None);
        assert_eq!(parse_run_id(" 77"), None);
        assert_eq!(parse_run_id("2147483648"), None);
    }
}

#[cfg(test)]
mod compute_http_tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode, header},
    };
    use serde_json::json;
    use tower::ServiceExt;

    async fn request(path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let app = compute_routes().with_state(ComputeState {
            token: Arc::from("test-secret"),
        });
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(value) = token {
            builder = builder.header(header::AUTHORIZATION, value);
        }
        let response = app
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn failure_synthesis_preserves_deterministic_output_and_authentication() {
        let path = "/internal/v1/ai/failure-synthesis";
        let body = json!({"runId":"7", "evidence":[
            {"source":"trace", "title":"synthetic stack"},
            {"source":"repository", "title":"C:\\fixture\\checkout.TS/"},
            {"source":"history", "title":"two runs"},
            {"source":"kibana", "title":"log signal"},
            {"source":"logs", "title":"connection warning"},
            {"source":"repository", "title":"discarded.java"}
        ]});
        assert_eq!(
            request(path, None, body.clone()).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, output) = request(path, Some("Bearer test-secret"), body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            output,
            json!({"runId":"7", "summary":"Likely failure area identified from 6 ranked evidence item(s) for run 7.", "likelyRootCauses":[
                "1. Stack trace frames point to synthetic stack.",
                "2. Potential issue localized near checkout.",
                "3. Historical executions indicate recurring failures near two runs.",
                "4. External kibana evidence indicates log signal.",
                "5. Failure logs suggest instability around connection warning."
            ]})
        );
        let empty = json!({"runId":"0", "evidence":[]});
        let (status, output) = request(path, Some("Bearer test-secret"), empty).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            output,
            json!({"runId":"0", "summary":"No ranked evidence found for this failure context.", "likelyRootCauses":[
                "Insufficient indexed evidence for deterministic hypothesis generation."
            ]})
        );
    }

    #[tokio::test]
    async fn failure_prompt_checks_scope_and_bearer() {
        let path = "/internal/v1/projects/p/runs/7/results/r/ai/failure-prompt";
        let body = json!({"projectId":"p","testRunId":7,"resultId":"r","testName":"case","failureMessage":"","stackTrace":"","evidence":[{"source":"trace","title":"a","uri":"","relevanceScore":0.89},{"source":"trace","title":"b","uri":"","relevanceScore":1.005},{"source":"trace","title":"c","uri":"","relevanceScore":0.125}]});
        for token in [None, Some("Bearer wrong")] {
            assert_eq!(
                request(path, token, body.clone()).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        for (field, value) in [
            ("projectId", json!("other")),
            ("testRunId", json!(8)),
            ("resultId", json!("other")),
        ] {
            let mut invalid = body.clone();
            invalid[field] = value;
            assert_eq!(
                request(path, Some("Bearer test-secret"), invalid).await.0,
                StatusCode::BAD_REQUEST
            );
        }
        let (status, receipt) = request(path, Some("Bearer test-secret"), body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(receipt["projectId"], "p");
        assert_eq!(receipt["testRunId"], 7);
        assert_eq!(receipt["resultId"], "r");
        assert!(receipt["prompt"].as_str().unwrap().contains("(0.89)"));
        assert!(receipt["prompt"].as_str().unwrap().contains("(1.00)"));
        assert!(receipt["prompt"].as_str().unwrap().contains("(0.12)"));
    }

    #[tokio::test]
    async fn production_compute_routes_validate_http_contract() {
        let event_path = "/internal/v1/projects/p/notification-event";
        let message_path = "/internal/v1/projects/p/notification-message";
        let allure_path = "/internal/v1/projects/p/allure-scalars";
        let event = json!({"projectId":"p", "events":["run-broken","run-completion"], "failed":1, "broken":2});
        let message = json!({"projectId":"p", "event":"run-failed", "name":"\u{0422}\u{0435}\u{0441}\u{0442} \u{6e2c}\u{8a66}", "status":"failed", "passed":"1", "total":"2", "failed":"1", "broken":"0", "skipped":"0", "branch":null, "environment":null});
        let allure = json!({"projectId":"p", "inputs":[{"filename":"synthetic-result.json", "uuid":"bad", "name":"", "status":null, "fallbackUuid":"11111111-1111-4111-8111-111111111111"}]});
        for (path, body) in [
            (event_path, event.clone()),
            (message_path, message.clone()),
            (allure_path, allure.clone()),
        ] {
            for token in [None, Some("Bearer wrong")] {
                let (status, response) = request(path, token, body.clone()).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert_eq!(response["error"]["code"], "UNAUTHORIZED");
            }
            let mut foreign = body.clone();
            foreign["projectId"] = json!("other");
            let (status, response) = request(path, Some("Bearer test-secret"), foreign).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(response["error"]["code"].is_string());
        }
        let (status, result) = request(event_path, Some("Bearer test-secret"), event.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result, json!({"projectId":"p", "event":"run-broken"}));
        let (status, result) =
            request(message_path, Some("Bearer test-secret"), message.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            result,
            json!({"projectId":"p", "event":"run-failed", "title":"Test run failed: \u{0422}\u{0435}\u{0441}\u{0442} \u{6e2c}\u{8a66}", "message":"Status: failed\nPassed: 1/2\nFailed: 1\nBroken: 0\nSkipped: 0"})
        );
        let (status, result) =
            request(allure_path, Some("Bearer test-secret"), allure.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            result,
            json!({"projectId":"p", "items":[{"filename":"synthetic-result.json", "uuid":"11111111-1111-4111-8111-111111111111", "originalUuid":"bad", "name":"synthetic", "status":"unknown"}]})
        );
        let mut invalid_event = event;
        invalid_event["events"] = json!(["other"]);
        let mut invalid_message = message;
        invalid_message["event"] = json!("other");
        let mut invalid_allure = allure;
        invalid_allure["inputs"] = json!([]);
        for (path, body, code) in [
            (event_path, invalid_event, "INVALID_EVENT_INPUT"),
            (message_path, invalid_message, "INVALID_EVENT"),
            (allure_path, invalid_allure, "INVALID_ALLURE_BATCH"),
        ] {
            let (status, result) = request(path, Some("Bearer test-secret"), body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(result["error"]["code"], code);
        }
    }
}
