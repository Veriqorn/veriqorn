//! Index jobs. A job is a row of `index_job`, so it survives a restart and every
//! server on the database sees it. A server runs one job at a time, because one
//! may hold the sources of a project in memory, and a project has one running
//! job at a time.
//!
//! A worker takes a job with a lease token and renews the lease while it works.
//! A job whose lease has run out, because its server stopped, is taken again.
//! Every change of a worker names its token, and the index is replaced in the
//! transaction that completes the job. So a job that was taken over cannot
//! publish.

use super::{
    catalog::{self, Catalog, MAX_SOURCE_BYTES},
    repositories::{self, Content, Repository},
};
use crate::server::{auth::project, error::HttpError, state::ServerState};
use axum::http::StatusCode;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};
use tokio::task::JoinSet;
use tokio_postgres::{Row, Transaction};
use uuid::Uuid;

const MAX_WAITING: i64 = 100;
/// How many finished jobs are kept and listed.
const MAX_FINISHED: i64 = 100;
/// How long a job stays with a worker that does not renew it.
const LEASE_SECONDS: f64 = 60.0;
const HEARTBEAT: Duration = Duration::from_secs(10);
/// How often an idle worker looks for a job that another server left.
const POLL: Duration = Duration::from_secs(5);
/// A job that stops its server each time is given up.
const MAX_ATTEMPTS: i32 = 3;
const INTERRUPTED: &str = "Indexing was interrupted before completion.";
/// Held while jobs are added or taken, so that two servers do not add the same
/// job or take two jobs of one project.
const LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended('veriqorn/index-jobs', 0))";

/// The columns that [`Job::read`] takes.
macro_rules! columns {
    () => {
        r#""jobId", "projectId", status,
           to_char("createdAt", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
           to_char("finishedAt", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
           message, "catalogChunks", "progressCurrent", "progressPhase", "progressTotal",
           "progressRepository""#
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub project_id: String,
    pub status: Status,
    /// When the job was added.
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub catalog_chunks: i32,
    pub progress: Progress,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub current: i32,
    pub phase: String,
    pub total: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_repository: Option<String>,
}

impl Job {
    fn read(row: &Row) -> Self {
        let status = match row.get::<_, &str>(2) {
            "queued" => Status::Queued,
            "running" => Status::Running,
            "completed" => Status::Completed,
            _ => Status::Failed,
        };
        Self {
            id: row.get(0),
            project_id: row.get(1),
            status,
            started_at: row.get(3),
            finished_at: row.get(4),
            message: row.get(5),
            catalog_chunks: row.get(6),
            progress: Progress {
                current: row.get(7),
                phase: row.get(8),
                total: row.get(9),
                current_repository: row.get(10),
            },
        }
    }
}

/// A job that a worker holds.
#[derive(Clone)]
pub struct Claim {
    id: String,
    project: String,
    /// All repositories of the project when empty.
    repositories: Vec<String>,
    token: String,
    attempts: i32,
}

/// The newest job first: every job that waits or runs, and the last finished ones.
pub async fn list(state: &ServerState) -> Result<Vec<Job>, HttpError> {
    let sql = concat!(
        "SELECT ",
        columns!(),
        r#" FROM public.index_job ORDER BY "sequence" DESC LIMIT $1"#
    );
    let limit = 2 * MAX_WAITING + MAX_FINISHED;
    let rows = state.db().await?.query(sql, &[&limit]).await?;
    Ok(rows.iter().map(Job::read).collect())
}

/// Adds a job for an active project. A job that waits and does the same is
/// returned instead of a new one. One that runs may have read the sources already,
/// so it does not count.
pub async fn enqueue(
    state: &ServerState,
    project: String,
    mut repositories: Vec<String>,
) -> Result<Job, HttpError> {
    repositories.sort();
    repositories.dedup();
    // PostgreSQL has no text with this character, and no repository either.
    repositories.retain(|id| !id.contains('\0'));
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    transaction.execute(LOCK, &[]).await?;
    let job = add(&transaction, &project, &repositories).await?;
    transaction.commit().await?;
    state.ai.jobs.notify_one();
    Ok(job)
}

/// Adds a job for all repositories of a project once in a while, however many
/// servers ask for it. When there is one that waits, runs or was added less than
/// `pause` ago, the error is its age.
pub async fn enqueue_after(
    state: &ServerState,
    project: String,
    pause: Duration,
) -> Result<Result<Job, Duration>, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    transaction.execute(LOCK, &[]).await?;
    let sql = r#"
        SELECT extract(epoch FROM clock_timestamp() - "createdAt")::float8,
            status IN ('queued', 'running')
        FROM public.index_job WHERE "projectId" = $1 AND "repositoryIds" = '{}'
        ORDER BY "sequence" DESC LIMIT 1"#;
    if let Some(last) = transaction.query_opt(sql, &[&project]).await? {
        let age = Duration::try_from_secs_f64(last.get(0)).unwrap_or_default();
        if last.get(1) || age < pause {
            return Ok(Err(age));
        }
    }
    let job = add(&transaction, &project, &[]).await?;
    transaction.commit().await?;
    state.ai.jobs.notify_one();
    Ok(Ok(job))
}

/// What a change of local sources needs.
pub enum Change {
    /// This job, which waits.
    Job(Job),
    /// To look again when the job that runs is done: it may have read the files
    /// before the change or after it.
    Later,
    /// Nothing: the index has it.
    Indexed,
}

/// Adds a job for local repositories that have changed, unless another server has
/// done so. `fingerprints` are those of the repositories now, and `seen` those
/// that this server knew before. Of a repository that is not in `seen`, only a
/// change since its last index job counts.
pub async fn enqueue_change(
    state: &ServerState,
    project: String,
    fingerprints: &BTreeMap<String, String>,
    seen: &BTreeMap<String, String>,
) -> Result<Change, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    transaction.execute(LOCK, &[]).await?;
    let sql = r#"
        SELECT 1 FROM public.index_job WHERE "projectId" = $1 AND status = 'running'
            AND ("repositoryIds" = '{}' OR "repositoryIds" @> $2)"#;
    let ids: Vec<&String> = fingerprints.keys().collect();
    let running = transaction.query_opt(sql, &[&project, &ids]).await?;
    if running.is_some() {
        return Ok(Change::Later);
    }
    // A job writes this when it ends. So it is read after the look for one.
    let summary = catalog::summary(&*transaction, &project).await?;
    let revisions = summary.unwrap_or_default().revisions;
    let is_indexed = |(id, now): (&String, &String)| match revisions.get(id) {
        Some(revision) => revision.commit == *now,
        None => !seen.contains_key(id),
    };
    if fingerprints.iter().all(is_indexed) {
        return Ok(Change::Indexed);
    }
    let job = add(&transaction, &project, &[]).await?;
    transaction.commit().await?;
    state.ai.jobs.notify_one();
    Ok(Change::Job(job))
}

/// The caller holds the [`LOCK`].
async fn add(
    transaction: &Transaction<'_>,
    project: &str,
    repositories: &[String],
) -> Result<Job, HttpError> {
    let sql = concat!(
        "SELECT ",
        columns!(),
        r#" FROM public.index_job
            WHERE "projectId" = $1 AND "repositoryIds" = $2 AND status = 'queued'
            ORDER BY "sequence" LIMIT 1"#
    );
    let same = transaction
        .query_opt(sql, &[&project, &repositories])
        .await?;
    if let Some(row) = same {
        return Ok(Job::read(&row));
    }
    let sql = "SELECT count(*) FROM public.index_job WHERE status = 'queued'";
    let waiting: i64 = transaction.query_one(sql, &[]).await?.get(0);
    if waiting >= MAX_WAITING {
        return Err(HttpError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "INDEX_QUEUE_FULL",
            "Too many index jobs are waiting",
        ));
    }
    let sql = concat!(
        r#"INSERT INTO public.index_job ("jobId", "projectId", "repositoryIds", status)
           VALUES ($1, $2, $3, 'queued') RETURNING "#,
        columns!()
    );
    let id = Uuid::new_v4().simple().to_string();
    let row = transaction
        .query_one(sql, &[&id, &project, &repositories])
        .await?;
    let sql = r#"DELETE FROM public.index_job WHERE "jobId" IN (
        SELECT "jobId" FROM public.index_job WHERE status IN ('completed', 'failed')
        ORDER BY "sequence" DESC OFFSET $1)"#;
    transaction.execute(sql, &[&MAX_FINISHED]).await?;
    Ok(Job::read(&row))
}

/// Runs jobs as long as the process lives.
pub async fn worker(state: ServerState) {
    loop {
        match run_next(&state).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => eprintln!("Unable to run an index job: {error}"),
        }
        let _ = tokio::time::timeout(POLL, state.ai.jobs.notified()).await;
    }
}

/// Takes the next job and runs it to its end. `false` when there is none.
pub(crate) async fn run_next(state: &ServerState) -> Result<bool, HttpError> {
    let Some(claim) = claim(state).await? else {
        return Ok(false);
    };
    if claim.attempts > MAX_ATTEMPTS {
        fail(state, &claim, INTERRUPTED).await?;
        return Ok(true);
    }
    // A task of its own, so a panic ends only this job. Dropping it, also when
    // the worker is dropped, stops the indexing.
    let mut task = JoinSet::new();
    let (owned_state, owned_claim) = (state.clone(), claim.clone());
    task.spawn(async move { build(&owned_state, &owned_claim).await });
    let outcome = loop {
        tokio::select! {
            done = task.join_next() => break done,
            () = tokio::time::sleep(HEARTBEAT) => match renew(state, &claim).await {
                Ok(false) => return Ok(true),
                Ok(true) => {}
                Err(error) => eprintln!("Unable to renew an index job: {error}"),
            },
        }
    };
    let failure = match outcome {
        Some(Ok(Ok(()))) | None => return Ok(true),
        Some(Ok(Err(error))) => error,
        Some(Err(cause)) => HttpError::internal(cause),
    };
    let message = match failure.status {
        // The log has the reason.
        StatusCode::INTERNAL_SERVER_ERROR => "Indexing failed. Check server logs for details.",
        _ => &failure.message,
    };
    fail(state, &claim, message).await?;
    Ok(true)
}

/// The oldest job that waits for a project without a running one, or a job whose
/// worker has stopped.
async fn claim(state: &ServerState) -> Result<Option<Claim>, HttpError> {
    let token = Uuid::new_v4().to_string();
    let sql = r#"
        UPDATE public.index_job SET
            status = 'running', "leaseToken" = $1::text::uuid, attempts = attempts + 1,
            "updatedAt" = now(), "progressPhase" = 'preparing', "progressCurrent" = 0,
            "progressTotal" = 0, "progressRepository" = NULL
        WHERE "jobId" = (
            SELECT job."jobId" FROM public.index_job AS job
            WHERE (job.status = 'queued' AND NOT EXISTS (
                    SELECT 1 FROM public.index_job AS other
                    WHERE other."projectId" = job."projectId" AND other.status = 'running'))
                OR (job.status = 'running' AND job."updatedAt" < now() - make_interval(secs => $2))
            ORDER BY job."sequence" LIMIT 1 FOR UPDATE SKIP LOCKED)
        RETURNING "jobId", "projectId", "repositoryIds", attempts"#;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    transaction.execute(LOCK, &[]).await?;
    let row = transaction
        .query_opt(sql, &[&token, &LEASE_SECONDS])
        .await?;
    transaction.commit().await?;
    Ok(row.map(|row| Claim {
        id: row.get(0),
        project: row.get(1),
        repositories: row.get(2),
        token,
        attempts: row.get(3),
    }))
}

/// Keeps the job. `false` when it is finished, another worker has it, or the
/// project is gone.
async fn renew(state: &ServerState, claim: &Claim) -> Result<bool, HttpError> {
    let sql = r#"UPDATE public.index_job SET "updatedAt" = now()
        WHERE "jobId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let db = state.db().await?;
    Ok(db.execute(sql, &[&claim.id, &claim.token]).await? > 0)
}

fn taken_over() -> HttpError {
    HttpError::new(StatusCode::CONFLICT, "INDEX_JOB_TAKEN_OVER", INTERRUPTED)
}

/// Shows where the job is. Fails when it is not this worker's any more.
async fn progress(
    state: &ServerState,
    claim: &Claim,
    phase: &str,
    (current, total): (usize, usize),
    repository: Option<&str>,
) -> Result<(), HttpError> {
    let sql = r#"UPDATE public.index_job SET
            "progressPhase" = $3, "progressCurrent" = $4, "progressTotal" = $5,
            "progressRepository" = $6, "updatedAt" = now()
        WHERE "jobId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let count = |number| i32::try_from(number).unwrap_or(i32::MAX);
    let (current, total) = (count(current), count(total));
    let db = state.db().await?;
    let changed = db
        .execute(
            sql,
            &[
                &claim.id,
                &claim.token,
                &phase,
                &current,
                &total,
                &repository,
            ],
        )
        .await?;
    if changed == 0 {
        return Err(taken_over());
    }
    Ok(())
}

/// Ends the job with success, in the transaction that writes its result. Fails
/// when the job is not this worker's any more, so that nothing is written.
pub(super) async fn complete(
    transaction: &Transaction<'_>,
    claim: &Claim,
    chunks: usize,
    message: Option<&str>,
) -> Result<(), HttpError> {
    let sql = r#"UPDATE public.index_job SET
            status = 'completed', message = $3, "catalogChunks" = $4, "leaseToken" = NULL,
            "progressPhase" = 'completed', "progressCurrent" = "progressTotal",
            "progressRepository" = NULL, "finishedAt" = now(), "updatedAt" = now()
        WHERE "jobId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let chunks = i32::try_from(chunks).unwrap_or(i32::MAX);
    let changed = transaction
        .execute(sql, &[&claim.id, &claim.token, &message, &chunks])
        .await?;
    if changed == 0 {
        return Err(taken_over());
    }
    Ok(())
}

/// Does nothing when the job was taken over.
async fn fail(state: &ServerState, claim: &Claim, message: &str) -> Result<(), HttpError> {
    let sql = r#"UPDATE public.index_job SET
            status = 'failed', message = $3, "leaseToken" = NULL, "progressPhase" = 'failed',
            "progressRepository" = NULL, "finishedAt" = now(), "updatedAt" = now()
        WHERE "jobId" = $1 AND "leaseToken" = $2::text::uuid AND status = 'running'"#;
    let db = state.db().await?;
    db.execute(sql, &[&claim.id, &claim.token, &message])
        .await?;
    Ok(())
}

fn failure(message: impl Into<String>) -> HttpError {
    HttpError::new(StatusCode::BAD_GATEWAY, "INDEX_FAILED", message.into())
}

/// Reads the repositories, replaces the index and completes the job. A
/// repository that is not selected, has not changed or cannot be read keeps its
/// files in the index.
async fn build(state: &ServerState, claim: &Claim) -> Result<(), HttpError> {
    let project = &claim.project;
    {
        let mut db = state.db().await?;
        let transaction = db.transaction().await?;
        project::lock_active(&transaction, project).await?;
    }
    let configured = repositories::configured(state, project).await?;
    let selected = |repository: &Repository| {
        claim.repositories.is_empty() || claim.repositories.contains(&repository.id)
    };
    let total = configured.iter().filter(|entry| selected(entry)).count();
    if total == 0 {
        return Err(failure(
            "No readable repositories were found. Check aiAnalysisRepositories settings.",
        ));
    }
    let old = catalog::stored(state, project).await?.unwrap_or_default();
    let summary = catalog::summary(&**state.db().await?, project).await?;
    let summary = summary.unwrap_or_default();
    let mut index = Catalog::default();
    let mut revisions = BTreeMap::new();
    let mut problems = Vec::new();
    let mut changed = false;
    let mut read = 0;
    for repository in &configured {
        let id = &repository.id;
        let indexed = old.repository_ids.contains(id);
        let known = summary.revisions.get(id).filter(|_| indexed);
        let mut content = Content::Unchanged;
        if selected(repository) {
            progress(state, claim, "preparing", (read, total), Some(id)).await?;
            read += 1;
            match repository.read(state, known).await {
                Ok(new) => content = new,
                Err(reason) => problems.push(format!("Repository {id}: {reason}.")),
            }
        }
        match content {
            Content::Files(files, revision) => {
                changed = true;
                index.files.extend(files);
                revisions.extend(revision.map(|revision| (id.clone(), revision)));
            }
            Content::Unchanged if indexed => {
                let files = old.files.iter().filter(|file| file.repository == *id);
                let (kept, excluded): (Vec<_>, Vec<_>) =
                    files.partition(|file| repository.takes(&file.path));
                changed |= !excluded.is_empty();
                index.files.extend(kept.into_iter().cloned());
                revisions.extend(known.map(|known| (id.clone(), known.clone())));
            }
            Content::Unchanged => continue,
        }
        index.repository_ids.push(id.clone());
        let bytes: usize = index.files.iter().map(|file| file.content.len()).sum();
        if bytes > MAX_SOURCE_BYTES {
            return Err(failure(format!(
                "The repositories have more than {} MiB of source text together. Limit them with includeExtensions and excludeDirs.",
                MAX_SOURCE_BYTES / 1024 / 1024
            )));
        }
    }
    let message = (!problems.is_empty()).then(|| problems.join(" "));
    if problems.len() == total {
        return Err(failure(message.unwrap_or_default()));
    }
    let kept: HashSet<&String> = index.repository_ids.iter().collect();
    changed |= old.repository_ids.iter().any(|id| !kept.contains(id));
    if !changed {
        let message = message.unwrap_or_else(|| "The index is up to date.".into());
        let mut db = state.db().await?;
        let transaction = db.transaction().await?;
        complete(&transaction, claim, old.chunk_count(), Some(&message)).await?;
        transaction.commit().await?;
        return Ok(());
    }
    let files = index.files.len();
    progress(state, claim, "persisting", (files, files), None).await?;
    drop(old);
    let job = Some((claim, message.as_deref()));
    catalog::publish(state, project, index, revisions, job).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{
        ai::{auto_index, testing::Directory},
        testing::TestServer,
    };
    use serde_json::{Value, json};
    use std::time::Instant;

    /// A server without a worker, with one local repository.
    async fn server(directory: &Directory) -> (TestServer, String) {
        directory.write("src/a.ts", "export const a = 1;\n");
        let server = TestServer::start_with(&[(
            "LOCAL_REPOSITORY_ROOTS",
            directory.path().to_str().unwrap(),
        )])
        .await;
        let repositories = json!([{"id": "app", "localPath": directory.path()}]).to_string();
        let sql = "INSERT INTO public.settings (key, value) VALUES ('aiAnalysisRepositories', $1)";
        let db = server.database.db().await;
        db.execute(sql, &[&repositories]).await.unwrap();
        (server, "default".into())
    }

    async fn job(server: &TestServer, id: &str) -> Job {
        let jobs = list(&server.state).await.unwrap();
        jobs.into_iter().find(|job| job.id == id).unwrap()
    }

    async fn execute(server: &TestServer, sql: &str) {
        let db = server.database.db().await;
        db.batch_execute(sql).await.unwrap();
    }

    /// Makes the leases of the running jobs run out.
    const STOPPED: &str = r#"UPDATE public.index_job SET "updatedAt" = now() - interval '2 minutes'
        WHERE status = 'running'"#;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_waiting_job_survives_a_restart() {
        let directory = Directory::new();
        let (first, project) = server(&directory).await;
        let added = enqueue(&first.state, project.clone(), Vec::new())
            .await
            .unwrap();
        let same = enqueue(&first.state, project.clone(), Vec::new())
            .await
            .unwrap();
        assert_eq!(same.id, added.id);
        let other = enqueue(&first.state, project, vec!["app".into()])
            .await
            .unwrap();
        assert_ne!(other.id, added.id);

        // Another process over the same database, with the same configuration.
        let database = first.database;
        let roots = directory.path().to_str().unwrap().to_owned();
        let second = TestServer::over_with(database, &[("LOCAL_REPOSITORY_ROOTS", &roots)]);
        assert_eq!(job(&second, &added.id).await.status, Status::Queued);
        assert!(run_next(&second.state).await.unwrap());
        let done = job(&second, &added.id).await;
        assert_eq!((done.status, done.catalog_chunks), (Status::Completed, 1));
        assert!(run_next(&second.state).await.unwrap());
        assert_eq!(job(&second, &other.id).await.status, Status::Completed);
        assert!(!run_next(&second.state).await.unwrap());
    }

    /// Moves the jobs into the past, as the database has its own clock.
    async fn age(server: &TestServer, minutes: u64) {
        let sql = format!(
            r#"UPDATE public.index_job SET "createdAt" = "createdAt" - interval '{minutes} minutes'"#
        );
        execute(server, &sql).await;
    }

    async fn configure(server: &TestServer, config: Value) {
        let sql = "INSERT INTO public.settings (key, value) VALUES ('autoIndexConfig', $1)
                   ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value";
        let db = server.database.db().await;
        db.execute(sql, &[&config.to_string()]).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn servers_that_poll_start_one_job_together() {
        let directory = Directory::new();
        let (server, _) = server(&directory).await;
        let roots = directory.path().to_str().unwrap();
        let states = [
            server.state.clone(),
            server.another(&[("LOCAL_REPOSITORY_ROOTS", roots)]),
            server.another(&[("LOCAL_REPOSITORY_ROOTS", roots)]),
        ];
        configure(
            &server,
            json!({"enabled": true, "mode": "poll", "pollIntervalMinutes": 10, "watchLocalSources": false}),
        )
        .await;
        let start = Instant::now();
        let tick = async |minutes: u64| {
            let now = start + Duration::from_secs(minutes * 60);
            for state in &states {
                auto_index::tick(state, now).await.unwrap();
            }
            list(&server.state).await.unwrap().len()
        };
        assert_eq!(tick(0).await, 0);
        // The first job is done before the other servers look, or it still runs.
        for (turn, runs) in [(1, false), (2, true), (3, false)] {
            let now = start + Duration::from_secs(turn * 600);
            auto_index::tick(&states[0], now).await.unwrap();
            let held = claim(&server.state).await.unwrap().expect("a new job");
            if !runs {
                build(&server.state, &held).await.unwrap();
            }
            assert_eq!(tick(turn * 10).await, turn as usize, "turn {turn}");
            if runs {
                build(&server.state, &held).await.unwrap();
            }
            age(&server, 10).await;
        }
    }

    /// Without polling, only the watcher can find what happened before it looked.
    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_change_from_before_the_server_started_is_found() {
        let directory = Directory::new();
        let (server, _) = server(&directory).await;
        let roots = directory.path().to_str().unwrap();
        configure(&server, json!({"enabled": true})).await;
        let start = || server.another(&[("LOCAL_REPOSITORY_ROOTS", roots)]);
        let jobs = async |state: &ServerState| {
            auto_index::tick(state, Instant::now()).await.unwrap();
            list(state).await.unwrap().len()
        };
        // Nothing has been indexed, so nothing has changed since.
        assert_eq!(jobs(&start()).await, 0);
        enqueue(&server.state, "default".into(), Vec::new())
            .await
            .unwrap();
        assert!(run_next(&server.state).await.unwrap());
        assert_eq!(jobs(&start()).await, 1);

        directory.write("src/offline.ts", "export const offline = 1;\n");
        let restarted = start();
        assert_eq!(jobs(&restarted).await, 2);
        assert!(run_next(&server.state).await.unwrap());
        assert_eq!(jobs(&restarted).await, 2);
        assert_eq!(jobs(&start()).await, 2);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn servers_that_watch_start_one_job_and_lose_no_change() {
        let directory = Directory::new();
        let (server, _) = server(&directory).await;
        let roots = directory.path().to_str().unwrap();
        let states = [
            server.state.clone(),
            server.another(&[("LOCAL_REPOSITORY_ROOTS", roots)]),
            server.another(&[("LOCAL_REPOSITORY_ROOTS", roots)]),
        ];
        configure(&server, json!({"enabled": true, "watchIntervalMinutes": 1})).await;
        let start = Instant::now();
        let minute = std::cell::Cell::new(0);
        let tick = async || {
            minute.set(minute.get() + 2);
            let now = start + Duration::from_secs(minute.get() * 60);
            for state in &states {
                auto_index::tick(state, now).await.unwrap();
            }
            list(&server.state).await.unwrap().len()
        };
        assert_eq!(tick().await, 0);

        // All servers see one change, and the job is done in between.
        directory.write("src/b.ts", "export const b = 1;\n");
        auto_index::tick(&states[0], start + Duration::from_secs(180))
            .await
            .unwrap();
        assert!(run_next(&server.state).await.unwrap());
        assert_eq!(tick().await, 1);
        assert_eq!(tick().await, 1);

        // They see one change while the job for it runs.
        directory.write("src/c.ts", "export const c = 1;\n");
        assert_eq!(tick().await, 2);
        let held = claim(&server.state).await.unwrap().expect("a new job");
        assert_eq!(tick().await, 2);
        build(&server.state, &held).await.unwrap();
        assert_eq!(tick().await, 2);

        // Another change comes after the running job has read the files.
        directory.write("src/d.ts", "export const d = 1;\n");
        assert_eq!(tick().await, 3);
        let held = claim(&server.state).await.unwrap().expect("a new job");
        build(&server.state, &held).await.unwrap();
        execute(
            &server,
            r#"UPDATE public.index_job SET status = 'running' WHERE "sequence" = 3"#,
        )
        .await;
        directory.write("src/e.ts", "export const e = 1;\n");
        assert_eq!(tick().await, 3);
        execute(
            &server,
            r#"UPDATE public.index_job SET status = 'completed' WHERE "sequence" = 3"#,
        )
        .await;
        assert_eq!(tick().await, 4);
        assert!(run_next(&server.state).await.unwrap());
        assert_eq!(tick().await, 4);
        let index = catalog::load(&server.state, "default")
            .await
            .unwrap()
            .unwrap();
        assert!(index.paths().contains(&"src/e.ts"));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_job_runs_once_and_a_project_has_one_running_job() {
        let directory = Directory::new();
        let (server, project) = server(&directory).await;
        let first = enqueue(&server.state, project.clone(), Vec::new())
            .await
            .unwrap();
        let second = enqueue(&server.state, project, vec!["app".into()])
            .await
            .unwrap();
        let (a, b) = tokio::join!(claim(&server.state), claim(&server.state));
        let claims: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].id, first.id);
        assert!(claim(&server.state).await.unwrap().is_none());
        assert_eq!(job(&server, &second.id).await.status, Status::Queued);
        assert!(renew(&server.state, &claims[0]).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_abandoned_job_is_taken_over_and_the_old_worker_writes_nothing() {
        let directory = Directory::new();
        let (server, project) = server(&directory).await;
        let added = enqueue(&server.state, project.clone(), Vec::new())
            .await
            .unwrap();
        let stale = claim(&server.state).await.unwrap().unwrap();
        execute(&server, STOPPED).await;
        let current = claim(&server.state).await.unwrap().unwrap();
        assert_eq!((current.id.as_str(), current.attempts), (&*added.id, 2));

        assert!(!renew(&server.state, &stale).await.unwrap());
        let refused = progress(&server.state, &stale, "preparing", (0, 1), None).await;
        assert_eq!(refused.unwrap_err().code, "INDEX_JOB_TAKEN_OVER");
        let index = Catalog {
            repository_ids: vec!["stale".into()],
            ..Catalog::default()
        };
        let publishing = Some((&stale, None));
        let refused = catalog::publish(&server.state, &project, index, BTreeMap::new(), publishing);
        assert_eq!(refused.await.unwrap_err().code, "INDEX_JOB_TAKEN_OVER");
        assert!(
            catalog::summary(&**server.database.db().await, &project)
                .await
                .unwrap()
                .is_none()
        );
        fail(&server.state, &stale, "stale").await.unwrap();
        assert_eq!(job(&server, &added.id).await.status, Status::Running);

        build(&server.state, &current).await.unwrap();
        let done = job(&server, &added.id).await;
        assert_eq!((done.status, done.message), (Status::Completed, None));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_job_that_stops_its_server_every_time_is_given_up() {
        let directory = Directory::new();
        let (server, project) = server(&directory).await;
        let added = enqueue(&server.state, project, Vec::new()).await.unwrap();
        for _ in 0..MAX_ATTEMPTS {
            assert!(claim(&server.state).await.unwrap().is_some());
            execute(&server, STOPPED).await;
        }
        assert!(run_next(&server.state).await.unwrap());
        let failed = job(&server, &added.id).await;
        assert_eq!(failed.status, Status::Failed);
        assert_eq!(failed.message.as_deref(), Some(INTERRUPTED));
        assert!(failed.finished_at.is_some());
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn old_finished_jobs_are_removed_and_the_queue_has_a_limit() {
        let directory = Directory::new();
        let (server, project) = server(&directory).await;
        execute(
            &server,
            r#"INSERT INTO public.index_job ("jobId", "projectId", "repositoryIds", status)
               SELECT 'done' || n, 'default', '{}', 'failed' FROM generate_series(1, 120) AS n;
               INSERT INTO public.index_job ("jobId", "projectId", "repositoryIds", status)
               SELECT 'waiting' || n, 'default', ARRAY[n::text], 'queued'
               FROM generate_series(1, 99) AS n"#,
        )
        .await;
        enqueue(&server.state, project.clone(), Vec::new())
            .await
            .unwrap();
        let jobs = list(&server.state).await.unwrap();
        let count = |status| jobs.iter().filter(|job| job.status == status).count();
        assert_eq!((count(Status::Failed), count(Status::Queued)), (100, 100));
        assert!(jobs.iter().all(|job| job.id != "done1"));
        let refused = enqueue(&server.state, project, vec!["more".into()]).await;
        assert_eq!(refused.unwrap_err().code, "INDEX_QUEUE_FULL");
        assert_eq!(
            serde_json::to_value(&jobs[0].progress).unwrap(),
            json!({"current": 0, "phase": "queued", "total": 0})
        );
        assert!(
            serde_json::to_value(&jobs[0])
                .unwrap()
                .get("message")
                .is_none()
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_job_of_a_deleted_project_goes_with_it() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let body = json!({"name": "Shop"});
        let project = server.data("POST", "/api/v1/projects", &admin, body).await;
        let project = project["id"].as_str().unwrap().to_owned();
        enqueue(&server.state, project.clone(), Vec::new())
            .await
            .unwrap();
        let path = format!("/api/v1/projects/{project}?permanent=true");
        server.data("DELETE", &path, &admin, Value::Null).await;
        assert!(list(&server.state).await.unwrap().is_empty());
    }
}
