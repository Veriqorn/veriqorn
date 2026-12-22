//! Test runs, their results and the files in them.
//!
//! [`end`] and [`Ended::announce`] are for every route that ends a run.

pub mod attachments;
mod other_paths;
pub mod results;
#[cfg(test)]
mod tests;
pub mod trace;

use super::{imports, notifications::runs as notifications};
use crate::{
    run_reads::{self, RunFilter},
    run_writes::{self, CreateRun},
    server::{
        auth::{
            ProjectMaintainer, ProjectViewer,
            project::{self, ProjectRole},
        },
        error::HttpError,
        events::RunEventKind,
        http::{JsonBody, Reply, ok},
        routes::Routes,
        state::ServerState,
        timestamps::{now, publish},
        validation::{check, parse_date_time, query, row_id, to_iso},
    },
};
use axum::{
    extract::{Path, State},
    http::{Method, Uri},
};
use serde_json::{Value, json};
use tokio_postgres::{GenericClient, Transaction};
use uuid::Uuid;

const RUNS: &str = "/api/v1/projects/{projectId}/runs";
const RUN: &str = "/api/v1/projects/{projectId}/runs/{runId}";
const RESULTS: &str = "/api/v1/projects/{projectId}/runs/{runId}/results";
const TRACE: &str = "/api/v1/public/traces/{token}";
const ATTACHMENT: &str = "/api/v1/projects/{projectId}/runs/{runId}/attachments/{attachmentId}";

const VALIDATION: &str = "RUN_VALIDATION";
const STATUSES: &[&str] = &["completed", "failed", "running"];
const PAGE_SIZE: i64 = 10;
const MAX_PAGE_SIZE: i64 = 100;

pub fn routes() -> Routes {
    Routes::default()
        .get(RUNS, list)
        .post(RUNS, create)
        .get(RUN, get)
        .post(
            "/api/v1/projects/{projectId}/runs/{runId}/complete",
            complete,
        )
        .get(RESULTS, results::list)
        .get(ATTACHMENT, attachments::download)
        .legacy(
            Method::GET,
            "/api/v1/projects/{projectId}/results/runs/{runId}",
            RESULTS,
            results::list,
        )
        .legacy(
            Method::GET,
            "/api/v1/projects/{projectId}/results/runs/{runId}/attachments/{attachmentId}",
            ATTACHMENT,
            attachments::download,
        )
        .legacy(
            Method::GET,
            "/test-results/run/{runId}",
            RESULTS,
            other_paths::old_results,
        )
        .legacy(
            Method::GET,
            "/test-results/run/{runId}/attachments/{attachmentId}",
            ATTACHMENT,
            other_paths::old_attachment,
        )
        .get(TRACE, other_paths::trace_file)
        .legacy(
            Method::GET,
            "/api/v1/results/traces/{token}",
            TRACE,
            other_paths::trace_file,
        )
        .legacy(
            Method::GET,
            "/api/v1/test-results/traces/{token}",
            TRACE,
            other_paths::trace_file,
        )
        // Bun does not mark this one as old.
        .get("/test-results/traces/{token}", other_paths::trace_file)
}

/// Reads the path parameter `{runId}`.
pub fn run_id(value: &str) -> Result<i32, HttpError> {
    row_id(
        value,
        || HttpError::bad_request(VALIDATION, "Invalid run id"),
        || not_found(value),
    )
}

pub fn not_found(id: impl std::fmt::Display) -> HttpError {
    HttpError::not_found("RUN_NOT_FOUND", format!("Test run not found: {id}"))
}

/// The run as the API shows it, with its statistics.
pub async fn read(
    db: &(impl GenericClient + Sync),
    project: &str,
    id: i32,
) -> Result<Value, HttpError> {
    let (run_sql, stats_sql) = (run_reads::RUN_SQL, run_reads::RUN_STATS_SQL);
    let run = run_reads::fetch_run(db, run_sql, stats_sql, project, id).await?;
    run.map(public).ok_or_else(|| not_found(id))
}

fn public(mut run: Value) -> Value {
    // The column is JSON without a schema.
    let tags: Vec<&str> = run["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| tag.as_str().map(str::trim))
        .filter(|tag| !tag.is_empty())
        .collect();
    run["tags"] = json!(tags);
    publish(run, &["startTime", "endTime"])
}

async fn list(
    State(state): State<ServerState>,
    access: ProjectViewer,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let input = query(&uri);
    let query = check(&input, VALIDATION, "Invalid run query", |fields| {
        let mut date = |name| {
            let date = fields.text(name).date_time().optional();
            date.and_then(|date| parse_date_time(&date)).map(to_iso)
        };
        let (date_from, date_to) = (date("dateFrom"), date("dateTo"));
        let mut text = |name| fields.text(name).trim().storable().optional();
        let (branch, search) = (text("branch"), text("search"));
        let limit = fields.positive_integer("limit").unwrap_or(PAGE_SIZE);
        if limit > MAX_PAGE_SIZE {
            let message = format!("Too big: expected number to be <={MAX_PAGE_SIZE}");
            fields.push("limit", "too_big", message);
        }
        ListQuery {
            date_from: date_from.unwrap_or_default(),
            date_to: date_to.unwrap_or_default(),
            branch: branch.unwrap_or_default(),
            search: like_pattern(&search.unwrap_or_default()),
            limit,
            page: fields.positive_integer("page").unwrap_or(1),
            sort_by: fields
                .one_of("sortBy", &run_reads::SORT_FIELDS)
                .unwrap_or("startTime"),
            ascending: fields.one_of("sortOrder", &["asc", "desc"]) == Some("asc"),
            status: fields.one_of("status", STATUSES).unwrap_or_default(),
        }
    })?;
    let filter = RunFilter {
        status: query.status,
        search: &query.search,
        branch: &query.branch,
        date_from: &query.date_from,
        date_to: &query.date_to,
        page: query.page,
        limit: query.limit,
        offset: (query.page - 1).saturating_mul(query.limit),
    };
    let sql = run_reads::run_list_sql(query.sort_by, query.ascending);
    let db = state.db().await?;
    let mut runs = run_reads::fetch_runs(&**db, sql.as_str(), &access.project_id, &filter).await?;
    if let Some(items) = runs["items"].as_array_mut() {
        for item in items {
            *item = public(item.take());
        }
    }
    Ok(ok(runs))
}

struct ListQuery {
    date_from: String,
    date_to: String,
    branch: String,
    search: String,
    limit: i64,
    page: i64,
    sort_by: &'static str,
    ascending: bool,
    status: &'static str,
}

/// What a user searches for is plain text, not a pattern.
fn like_pattern(text: &str) -> String {
    let mut pattern = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\%_".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

async fn get(
    State(state): State<ServerState>,
    access: ProjectViewer,
    Path((_, run)): Path<(String, String)>,
) -> Result<Reply, HttpError> {
    let id = run_id(&run)?;
    let db = state.db().await?;
    Ok(ok(read(&**db, &access.project_id, id).await?))
}

async fn create(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let project = &access.project_id;
    let new = check(&body, VALIDATION, "Invalid run payload", |fields| {
        CreateRun {
            project_id: project.clone(),
            branch: fields.text("branch").trim().storable().optional(),
            environment: fields.text("environment").trim().storable().optional(),
            name: fields.text("name").trim().min(1).storable().required(),
            tags: fields.texts("tags").unwrap_or_default(),
            uuid: fields
                .text("uuid")
                .trim()
                .min(1)
                .storable()
                .optional()
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            start_time: now(),
            time_zone: "UTC".into(),
        }
    })?;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project, role).await?;
    let id = run_writes::insert_run(&*transaction, &new).await?;
    let run = read(&*transaction, project, id).await?;
    transaction.commit().await?;
    state.events.publish(RunEventKind::Started, project, id);
    Ok(ok(run))
}

async fn complete(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    Path((_, run)): Path<(String, String)>,
) -> Result<Reply, HttpError> {
    let id = run_id(&run)?;
    let project = &access.project_id;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project, role).await?;
    let ended = end(&transaction, project, id, Outcome::Completed).await?;
    imports::forget_interrupted(&*transaction, id).await?;
    transaction.commit().await?;
    drop(db);
    Ok(ok(ended.announce(&state)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    /// The import of the run did not succeed.
    Failed,
}

impl Outcome {
    fn status(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// A run after [`end`]. Call [`Ended::announce`] after the commit.
#[must_use]
pub struct Ended {
    project_id: String,
    run_id: i32,
    run: Value,
    outcome: Outcome,
    changed: bool,
}

/// Ends a run in the transaction of the caller, who has checked the role. A run
/// that has ended this way already keeps its end time, and so does one that fails
/// after its end.
pub async fn end(
    transaction: &Transaction<'_>,
    project: &str,
    run_id: i32,
    outcome: Outcome,
) -> Result<Ended, HttpError> {
    // The lock makes one of two requests at the same time the first.
    let current = transaction
        .query_opt(
            r#"
        SELECT status = $3 AND "endTime" IS NOT NULL,
            to_char("endTime", 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
        FROM public.test_run
        WHERE id = $1 AND ("projectId" = $2 OR ($2 = 'default' AND "projectId" IS NULL))
        FOR UPDATE
    "#,
            &[&run_id, &project, &outcome.status()],
        )
        .await?
        .ok_or_else(|| not_found(run_id))?;
    let changed = !current.get::<_, Option<bool>>(0).unwrap_or(false);
    if changed {
        let status = outcome.status();
        let before: Option<String> = current.get(1);
        let time = before.filter(|_| outcome == Outcome::Failed);
        let time = time.unwrap_or_else(now);
        run_writes::end_run(transaction, project, run_id, status, &time, "UTC").await?;
    }
    Ok(Ended {
        project_id: project.to_owned(),
        run_id,
        run: read(transaction, project, run_id).await?,
        outcome,
        changed,
    })
}

/// Gives a run the status that it had before it failed.
pub async fn restore(
    transaction: &Transaction<'_>,
    run_id: i32,
    status: &str,
) -> Result<(), HttpError> {
    let restore = r#"
        UPDATE public.test_run SET status = $2::text,
            "endTime" = CASE WHEN $2::text <> 'running' THEN "endTime" END
        WHERE id = $1
    "#;
    transaction.execute(restore, &[&run_id, &status]).await?;
    Ok(())
}

impl Ended {
    /// Tells those who watch the project, starts the notifications about a
    /// completed run in the background, and returns the run for the response.
    pub fn announce(self, state: &ServerState) -> Value {
        if self.changed {
            let kind = RunEventKind::Finished;
            state.events.publish(kind, &self.project_id, self.run_id);
            if self.outcome == Outcome::Completed {
                notifications::dispatch(state, &self.project_id, self.run.clone());
            }
        }
        self.run
    }
}
