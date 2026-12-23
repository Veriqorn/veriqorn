//! Generation jobs. A job is a row of `kb_generation_job`, so it survives a
//! restart and every server on the database sees it. A project has one job at a
//! time.
//!
//! A worker takes a job with a lease token and renews the lease while it works.
//! A job whose lease has run out, because its server stopped, is taken again.
//! Every change of a worker names its token, and the articles are replaced in
//! the transaction that marks the job done. So a job that was taken over cannot
//! publish twice.

use super::articles::{self, Article, Draft};
use crate::server::{
    ai::{
        catalog::{self, Catalog, MAX_SOURCE_BYTES},
        repositories::{self, Content},
    },
    auth::project,
    error::HttpError,
    state::ServerState,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::task::JoinSet;
use tokio_postgres::{Client, Transaction};
use uuid::Uuid;

/// How long a job stays with a worker that does not renew it.
const LEASE_SECONDS: f64 = 60.0;
const HEARTBEAT: Duration = Duration::from_secs(10);
/// How often an idle worker looks for a job that another server left.
const POLL: Duration = Duration::from_secs(5);
/// A job that stops its server each time is given up.
const MAX_ATTEMPTS: i32 = 3;
const INTERRUPTED: &str = "KB generation was interrupted before completion.";

#[derive(Clone)]
pub(super) struct Claim {
    pub project: String,
    token: String,
    attempts: i32,
}

/// Adds a job for the project. Returns the id of the job that will run, and
/// whether it is a new one.
pub(super) async fn enqueue(
    transaction: &Transaction<'_>,
    project: &str,
) -> Result<(String, bool), HttpError> {
    let id = Uuid::new_v4().to_string();
    let sql = r#"
        INSERT INTO public.kb_generation_job AS job ("projectId", "jobId", status)
        VALUES ($1, $2::text::uuid, 'queued')
        ON CONFLICT ("projectId") DO UPDATE SET
            "jobId" = EXCLUDED."jobId", status = 'queued', "enqueuedAt" = now(),
            "startedAt" = NULL, "finishedAt" = NULL, "updatedAt" = now(), message = NULL,
            "progressCurrent" = 0, "progressTotal" = 0, "progressTopic" = '',
            attempts = 0, "leaseToken" = NULL
        WHERE job.status IN ('done', 'failed')"#;
    if transaction.execute(sql, &[&project, &id]).await? > 0 {
        return Ok((id, true));
    }
    let sql = r#"SELECT "jobId"::text FROM public.kb_generation_job WHERE "projectId" = $1"#;
    let row = transaction.query_one(sql, &[&project]).await?;
    Ok((row.get(0), false))
}

/// The job of the project, with the fields of the status route.
pub(super) async fn show(db: &Client, project: &str) -> Result<Option<Value>, HttpError> {
    let sql = r#"SELECT json_build_object(
               'jobId', "jobId", 'status', status,
               'startedAt', COALESCE("startedAt", "enqueuedAt"),
               'finishedAt', "finishedAt", 'updatedAt', "updatedAt", 'message', message,
               'progress', json_build_object('current', "progressCurrent",
                   'total', "progressTotal", 'currentTopic', "progressTopic"))
           FROM public.kb_generation_job WHERE "projectId" = $1"#;
    let row = db.query_opt(sql, &[&project]).await?;
    Ok(row.map(|row| row.get(0)))
}

/// The last job of Bun, which kept it in a setting. Nobody runs it any more.
pub(super) async fn left_by_bun(db: &Client, project: &str) -> Result<Option<Value>, HttpError> {
    let key = format!("aiKbGenerationJob:{project}");
    let sql = "SELECT value FROM public.settings WHERE key = $1";
    let row = db.query_opt(sql, &[&key]).await?;
    let job = row.and_then(|row| serde_json::from_str::<Value>(row.get(0)).ok());
    Ok(job.filter(|job| job["jobId"].is_string()).map(|mut job| {
        if !matches!(job["status"].as_str(), Some("done" | "failed")) {
            job["status"] = "failed".into();
            job["finishedAt"] = job["updatedAt"].clone();
            if job["message"].is_null() {
                job["message"] = INTERRUPTED.into();
            }
        }
        job
    }))
}

/// Runs jobs as long as the process lives.
pub async fn worker(state: ServerState) {
    loop {
        match run_next(&state).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => eprintln!("Unable to run KB generation: {error}"),
        }
        let _ = tokio::time::timeout(POLL, state.ai.knowledge.notified()).await;
    }
}

/// Takes the next job and runs it to its end. `false` when there is none.
pub(super) async fn run_next(state: &ServerState) -> Result<bool, HttpError> {
    let Some(claim) = claim(state).await? else {
        return Ok(false);
    };
    if claim.attempts > MAX_ATTEMPTS {
        fail(state, &claim, INTERRUPTED).await?;
        return Ok(true);
    }
    // A task of its own, so a panic ends only this job. Dropping it, also when
    // the worker is dropped, stops the generation.
    let mut task = JoinSet::new();
    task.spawn(run(state.clone(), claim.clone()));
    let outcome = loop {
        tokio::select! {
            done = task.join_next() => break done,
            () = tokio::time::sleep(HEARTBEAT) => match renew(state, &claim).await {
                Ok(false) => return Ok(true),
                Ok(true) => {}
                Err(error) => eprintln!("Unable to renew a KB generation job: {error}"),
            },
        }
    };
    let failure = match outcome {
        Some(Ok(Ok(()))) | None => return Ok(true),
        Some(Ok(Err(error))) => error,
        Some(Err(cause)) => HttpError::internal(cause),
    };
    if failure.status == StatusCode::INTERNAL_SERVER_ERROR {
        eprintln!("KB generation failed: {failure}");
        let message = "KB generation failed. Check server logs for details.";
        fail(state, &claim, message).await?;
    } else {
        fail(state, &claim, &failure.message).await?;
    }
    Ok(true)
}

async fn claim(state: &ServerState) -> Result<Option<Claim>, HttpError> {
    let token = Uuid::new_v4().to_string();
    let sql = r#"
        UPDATE public.kb_generation_job SET
            status = 'running', "leaseToken" = $1::text::uuid, attempts = attempts + 1,
            "startedAt" = COALESCE("startedAt", now()), "updatedAt" = now(),
            "progressCurrent" = 0, "progressTotal" = 0, "progressTopic" = ''
        WHERE "projectId" = (
            SELECT "projectId" FROM public.kb_generation_job
            WHERE status = 'queued'
                OR (status = 'running' AND "updatedAt" < now() - make_interval(secs => $2))
            ORDER BY "enqueuedAt" LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING "projectId", attempts"#;
    let db = state.db().await?;
    let row = db.query_opt(sql, &[&token, &LEASE_SECONDS]).await?;
    Ok(row.map(|row| Claim {
        project: row.get(0),
        token,
        attempts: row.get(1),
    }))
}

/// Keeps the job. `false` when another worker has it, or the project is gone.
async fn renew(state: &ServerState, claim: &Claim) -> Result<bool, HttpError> {
    let sql = r#"UPDATE public.kb_generation_job SET "updatedAt" = now()
        WHERE "projectId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let db = state.db().await?;
    let kept = db.execute(sql, &[&claim.project, &claim.token]).await?;
    Ok(kept > 0)
}

fn taken_over() -> HttpError {
    HttpError::new(StatusCode::CONFLICT, "KB_JOB_TAKEN_OVER", INTERRUPTED)
}

/// Shows where the job is. Fails when it is not this worker's any more.
pub(super) async fn progress(
    state: &ServerState,
    claim: &Claim,
    current: usize,
    total: usize,
    topic: &str,
) -> Result<(), HttpError> {
    let sql = r#"UPDATE public.kb_generation_job SET
            "progressCurrent" = $3, "progressTotal" = $4, "progressTopic" = $5, "updatedAt" = now()
        WHERE "projectId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let count = |number| i32::try_from(number).unwrap_or(i32::MAX);
    let (current, total) = (count(current), count(total));
    let db = state.db().await?;
    let changed = db
        .execute(
            sql,
            &[&claim.project, &claim.token, &current, &total, &topic],
        )
        .await?;
    if changed == 0 {
        return Err(taken_over());
    }
    Ok(())
}

/// Does nothing when the job was taken over.
async fn fail(state: &ServerState, claim: &Claim, message: &str) -> Result<(), HttpError> {
    let sql = r#"UPDATE public.kb_generation_job SET
            status = 'failed', message = $3, "leaseToken" = NULL,
            "finishedAt" = now(), "updatedAt" = now()
        WHERE "projectId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let db = state.db().await?;
    db.execute(sql, &[&claim.project, &claim.token, &message])
        .await?;
    Ok(())
}

/// Stops early when the project must not be generated for any more.
async fn run(state: ServerState, claim: Claim) -> Result<(), HttpError> {
    {
        let mut db = state.db().await?;
        let transaction = db.transaction().await?;
        project::lock_active(&transaction, &claim.project).await?;
    }
    let catalog = sources(&state, &claim.project).await?;
    let draft = articles::write(&state, &claim, catalog.clone()).await?;
    publish(&state, &claim, &catalog, draft).await
}

fn no_sources(problems: &[String]) -> HttpError {
    let mut message = "No indexed source files were found. Check the repository settings of this \
                       project and build the source index."
        .to_owned();
    for problem in problems {
        message.push(' ');
        message.push_str(problem);
    }
    HttpError::new(StatusCode::CONFLICT, "KB_NO_SOURCES", message)
}

/// The source index of this project, or, when it has none, the files of its
/// repositories. Those are not stored as an index.
async fn sources(state: &ServerState, project: &str) -> Result<Arc<Catalog>, HttpError> {
    if let Some(catalog) = catalog::present(state, project).await?
        && !catalog.files.is_empty()
    {
        return Ok(catalog);
    }
    let configured = repositories::configured(state, project).await?;
    let mut catalog = Catalog {
        generated_at: crate::server::timestamps::now(),
        ..Catalog::default()
    };
    let mut problems = Vec::new();
    let mut bytes = 0;
    for repository in &configured {
        match repository.read(state, None).await {
            Ok(Content::Files(files, _)) => {
                bytes += files.iter().map(|file| file.content.len()).sum::<usize>();
                if bytes > MAX_SOURCE_BYTES {
                    return Err(no_sources(&[format!(
                        "The repositories have more than {} MiB of source text together.",
                        MAX_SOURCE_BYTES / 1024 / 1024
                    )]));
                }
                catalog.files.extend(files);
                catalog.repository_ids.push(repository.id.clone());
            }
            Ok(Content::Unchanged) => {}
            Err(reason) => problems.push(format!("Repository {}: {reason}.", repository.id)),
        }
    }
    if catalog.files.is_empty() {
        return Err(no_sources(&problems));
    }
    Ok(Arc::new(catalog))
}

/// Replaces the articles and ends the job in one transaction.
async fn publish(
    state: &ServerState,
    claim: &Claim,
    catalog: &Catalog,
    draft: Draft,
) -> Result<(), HttpError> {
    let project = &claim.project;
    let count = draft.articles.len();
    let mut message = format!("Generated {count} KB articles.");
    if let Some(warning) = &draft.warning {
        message.push_str(&format!(
            " The language model failed, so some were written without it: {warning}"
        ));
    }
    let topic = draft.articles.last().map_or("", |last| &last.title);
    let topic = topic.to_owned();
    let rows: Vec<Value> = draft.articles.iter().map(Article::to_json).collect();
    let rows = json!(rows);

    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    project::lock_active(&transaction, project).await?;
    let sql = r#"SELECT 1 FROM public.kb_generation_job
        WHERE "projectId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'
        FOR UPDATE"#;
    if transaction
        .query_opt(sql, &[project, &claim.token])
        .await?
        .is_none()
    {
        return Err(taken_over());
    }
    let sql = r#"DELETE FROM public.kb_article WHERE "projectId" = $1"#;
    transaction.execute(sql, &[project]).await?;
    let sql = r#"
        INSERT INTO public.kb_article
            ("projectId", slug, title, content, category, "order", "generatedAt", "indexVersion",
             metadata)
        SELECT $1, slug, title, content, category, "order",
            $3::text::timestamptz AT TIME ZONE 'UTC', $3::text, metadata
        FROM jsonb_to_recordset($2) AS article (
            slug text, title text, content text, category text, "order" integer, metadata jsonb)"#;
    // The time of the index, which is also its version, as Bun wrote it.
    let version = &catalog.generated_at;
    transaction.execute(sql, &[project, &rows, version]).await?;
    let sql = r#"UPDATE public.kb_generation_job SET
            status = 'done', message = $2, "leaseToken" = NULL, "progressCurrent" = $3,
            "progressTotal" = $3, "progressTopic" = $4, "finishedAt" = now(), "updatedAt" = now()
        WHERE "projectId" = $1"#;
    let count = i32::try_from(count).unwrap_or(i32::MAX);
    transaction
        .execute(sql, &[project, &message, &count, &topic])
        .await?;
    transaction.commit().await?;
    Ok(())
}
