//! Writes a report into a run.
//!
//! All results are read once before anything is written, so a report without a
//! usable result leaves no run behind. After that the import goes in parts. A
//! part reads its results again, stores their files, and writes the rows in one
//! short transaction, as a transaction of a project makes its other writers
//! wait. The role of the user is checked again in each of them.
//!
//! An import has a mark while it works, see [`super::marks`]. [`watch`] cleans up
//! after those that have stopped together with their server.

use super::{
    allure::{self, Checksum, FileRef, Place, Step, TestResult},
    identity,
    marks::{self, Kind, Mark},
    report::{MAX_FILE, Report, Unreadable},
    slots::Slots,
};
use crate::{
    result_writes::{
        AttachmentContent, INSERT_ATTACHMENT, INSERT_STEP, NewAttachment, ResultInput, StepInput,
        insert_attachment_with, insert_result, insert_step_with,
    },
    run_writes::{self, CreateRun},
    server::{
        auth::{
            CurrentUser,
            project::{self, ProjectRole},
        },
        db::Connection,
        domains::runs::{self, Outcome},
        error::HttpError,
        events::RunEventKind,
        hex,
        state::ServerState,
        storage::{self, Batch, Category, NewContent, ObjectLocation, Saved, Writer},
        timestamps::now,
    },
    test_case_ids,
};
use deadpool_postgres::ClientWrapper;
use futures_util::{StreamExt, future::try_join_all, stream};
use ring::digest;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    mem,
    ops::DerefMut,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Semaphore, SemaphorePermit},
    task::spawn_blocking,
    time::{interval, sleep},
};
use tokio_postgres::{GenericClient, Statement, Transaction};
use uuid::Uuid;

const MIB: u64 = 1024 * 1024;

/// How much a part has, unless one result has more.
const PART_RESULTS: usize = 100;
const PART_ROWS: usize = 2000;
/// In memory, after parsing.
const PART_COST: usize = 64 * MIB as usize;
const PART_FILES: u64 = 64 * MIB;

/// How many steps and files the results of an import may have.
const MAX_ROWS: usize = 500_000;
/// How much an import may store. Results can name one file many times, and the
/// database has a copy for each of them.
const MAX_STORED: u64 = 1024 * MIB;
/// How many files of a part are stored at the same time.
const PARALLEL_FILES: usize = 8;
/// Content for the database that waits in memory. Larger files are read again.
const KEPT: usize = 8 * 1024;
/// How much the files of all imports may take, in MiB.
const MEMORY: u32 = 256;
/// A file for the database is in memory three times: as it was read, as a message
/// of the driver, and in the buffer of the connection.
const COPIES: u32 = 3;

const HEARTBEAT: Duration = Duration::from_secs(15);
const SWEEP: Duration = Duration::from_secs(60);

/// What the imports of the whole server may take.
pub struct ImportLimits {
    /// Taken before an upload is read.
    pub(super) slots: Slots,
    /// Bounds the parsed results in memory, and the database connections.
    parts: Semaphore,
    /// Bounds the files in memory, in MiB.
    pub(super) memory: Semaphore,
}

impl Default for ImportLimits {
    fn default() -> Self {
        Self {
            slots: Slots::default(),
            parts: Semaphore::new(3),
            memory: Semaphore::new(MEMORY as usize),
        }
    }
}

pub enum Target {
    New(NewRun),
    /// The results of the run with the same names go away. Its status stays.
    Replace(i32),
    /// The run gets more results, and is completed.
    Add(i32),
}

pub struct NewRun {
    pub name: String,
    pub branch: Option<String>,
    pub environment: Option<String>,
    pub tags: Vec<String>,
}

pub struct Imported {
    pub results: usize,
    /// What is not stored as the report has it, and how often.
    pub warnings: Warnings,
    pub run: Value,
}

type Warnings = BTreeMap<&'static str, usize>;

const UNREADABLE: &str = "a file of the report could not be read";
const TOO_LARGE: &str = "a file is too large and is stored without its content";
const MISSING: &str = "a result names a file that the report does not have";
const TOO_MUCH: &str = "the import has more than 1 GiB of files, the rest has no content";
const HIDDEN: &str =
    "another file of the report has the same name, and only the last one is imported";
const STILL_FAILED: &str =
    "another import into this run was interrupted, so the run is failed until that is repeated";

fn interrupted() -> HttpError {
    HttpError::conflict(
        "IMPORT_INTERRUPTED",
        "The run was deleted or ended while the import was running",
    )
}

/// Fails unless the project has this run.
pub async fn find_run(
    db: &(impl GenericClient + Sync),
    project: &str,
    id: i32,
) -> Result<(), HttpError> {
    let found = db.query_opt(RUN, &[&id, &project]).await?;
    found.map(|_| ()).ok_or_else(|| runs::not_found(id))
}

const RUN: &str = r#"
    SELECT 1 FROM public.test_run
    WHERE id = $1 AND ("projectId" = $2 OR ($2 = 'default' AND "projectId" IS NULL))
"#;

pub async fn run(
    state: &ServerState,
    user: &CurrentUser,
    project: &str,
    target: Target,
    report: Report,
) -> Result<Imported, HttpError> {
    let report = Arc::new(report);
    let replaces = matches!(target, Target::Replace(_));
    let survey = {
        let _turn = state.imports.parts.acquire().await;
        let report = report.clone();
        super::blocking(move || survey(&report, replaces)).await?
    };
    let writer = storage::writer(state).await?;
    let mark = start(state, user, project, &target, &survey.identity).await?;
    let mut import = Import {
        state,
        user,
        project,
        run_id: mark.run_id,
        mark: &mark,
        report,
        writer,
        left: MAX_STORED,
        replaced: survey.tests,
        warnings: survey.warnings,
        without_content: BTreeSet::new(),
        results: 0,
    };
    let run = match import.finish(survey.parts).await {
        Ok(run) => run,
        Err(error) => {
            // The reason is the answer to the client. A second error is in the log.
            let _ = give_up(state, project, &mark).await;
            return Err(error);
        }
    };
    Ok(Imported {
        results: import.results,
        warnings: import.warnings,
        run,
    })
}

/// What is in the results of a report.
struct Survey {
    parts: Vec<Vec<String>>,
    /// The tests, when their old results are to be deleted.
    tests: Tests,
    identity: identity::Tests,
    warnings: Warnings,
}

/// Tests by the checksum of their name.
type Tests = BTreeMap<Checksum, Vec<Place>>;

struct Surveyed {
    file: String,
    name: Checksum,
    cost: usize,
    files: u64,
    rows: usize,
}

/// It blocks.
fn survey(report: &Report, replaces: bool) -> Result<Survey, HttpError> {
    let mut found = Vec::new();
    let (mut tests, mut identity) = (Tests::new(), identity::Tests::default());
    let (mut warnings, mut rows) = (Warnings::new(), 0);
    for file in report.results() {
        let result = match read_result(report, file) {
            Ok(result) => result,
            Err(warning) => {
                *warnings.entry(warning).or_default() += 1;
                continue;
            }
        };
        for warning in &result.warnings {
            *warnings.entry(warning).or_default() += 1;
        }
        let sources: BTreeSet<&str> = result.files.iter().map(|file| &*file.source).collect();
        let sizes = sources.iter().filter_map(|source| report.size(source));
        let item = Surveyed {
            file: file.to_owned(),
            name: allure::checksum(&result.name),
            cost: result.cost,
            files: sizes.sum(),
            rows: result.steps.len() + result.files.len(),
        };
        rows += item.rows;
        if rows > MAX_ROWS {
            return Err(super::too_large(format!(
                "The results have more than {MAX_ROWS} steps and files"
            )));
        }
        let place = result.place();
        identity.add(&item.name, &place, result.parameters.as_ref());
        if replaces {
            tests.entry(item.name).or_default().push(place);
        }
        found.push(item);
    }
    if found.is_empty() {
        let reason = warnings.keys().next().copied().unwrap_or(UNREADABLE);
        return Err(super::invalid(format!(
            "The report has no test result that can be imported: {reason}"
        )));
    }
    if report.hidden > 0 {
        warnings.insert(HIDDEN, report.hidden);
    }
    if replaces {
        // The old results of a name are deleted together with the first new one.
        found.sort_by_key(|result| result.name);
    }
    Ok(Survey {
        parts: divide(found),
        tests,
        identity,
        warnings,
    })
}

fn divide(results: Vec<Surveyed>) -> Vec<Vec<String>> {
    let mut parts: Vec<Vec<String>> = Vec::new();
    let (mut cost, mut files, mut rows) = (0, 0, 0);
    for result in results {
        cost += result.cost;
        files += result.files;
        rows += result.rows;
        let fits = cost <= PART_COST && files <= PART_FILES && rows <= PART_ROWS;
        match parts.last_mut() {
            Some(part) if fits && part.len() < PART_RESULTS => part.push(result.file),
            _ => {
                parts.push(vec![result.file]);
                (cost, files, rows) = (result.cost, result.files, result.rows);
            }
        }
    }
    parts
}

fn read_result(report: &Report, file: &str) -> Result<TestResult, &'static str> {
    let content = report.read(file, allure::MAX_RESULT).map_err(warning)?;
    allure::parse(file, &content)
}

fn warning(error: Unreadable) -> &'static str {
    match error {
        Unreadable::Damaged(message) => message,
        Unreadable::TooLarge => TOO_LARGE,
        Unreadable::Io(error) => {
            eprintln!("A file of a report could not be read: {error}");
            UNREADABLE
        }
    }
}

/// Marks the import, and starts its run when it is to have a new one.
async fn start(
    state: &ServerState,
    user: &CurrentUser,
    project: &str,
    target: &Target,
    tests: &identity::Tests,
) -> Result<Mark, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    project::confirm_active(&transaction, user, project, ProjectRole::Maintainer).await?;
    let (run_id, kind) = match target {
        Target::New(run) => {
            let run = CreateRun {
                project_id: project.to_owned(),
                name: run.name.clone(),
                uuid: Uuid::new_v4().to_string(),
                tags: run.tags.clone(),
                environment: run.environment.clone(),
                branch: run.branch.clone(),
                start_time: now(),
                time_zone: "UTC".into(),
            };
            let id = run_writes::insert_run(&*transaction, &run).await?;
            (id, Kind::New)
        }
        Target::Add(id) => (*id, Kind::Add),
        Target::Replace(id) => (*id, Kind::Replace),
    };
    if !lock_run(&transaction, project, run_id, "KEY SHARE").await? {
        return Err(interrupted());
    }
    let mark = Mark::new(run_id, kind, tests);
    mark.insert(&transaction).await?;
    transaction.commit().await?;
    if kind == Kind::New {
        state.events.publish(RunEventKind::Started, project, run_id);
    }
    Ok(mark)
}

/// `false` when the project does not have this run any more.
async fn lock_run(
    transaction: &Transaction<'_>,
    project: &str,
    run_id: i32,
    strength: &str,
) -> Result<bool, HttpError> {
    let lock = format!("{RUN} FOR {strength}");
    let found = transaction.query_opt(&lock, &[&run_id, &project]).await?;
    Ok(found.is_some())
}

/// Ends with an error when the import was given up.
async fn beat(state: &ServerState, mark: &Mark) -> HttpError {
    loop {
        sleep(HEARTBEAT).await;
        // Without the database the import fails by itself.
        if let Ok(db) = state.db().await
            && let Ok(false) = mark.renew(&**db).await
        {
            return interrupted();
        }
    }
}

struct Import<'a> {
    state: &'a ServerState,
    user: &'a CurrentUser,
    project: &'a str,
    run_id: i32,
    mark: &'a Mark,
    report: Arc<Report>,
    writer: Writer,
    /// How much may still be stored, in bytes.
    left: u64,
    /// The tests whose old results are not deleted yet.
    replaced: Tests,
    warnings: Warnings,
    /// The files that are there but could not be stored.
    without_content: BTreeSet<String>,
    /// How many results are committed.
    results: usize,
}

/// The statements that an import repeats most.
struct Statements {
    step: Statement,
    attachment: Statement,
}

/// A stored file. Its first row is paid for.
struct Stored {
    saved: Saved,
    has_row: bool,
}

/// A connection for files up to a size. Its buffer stays as large as the largest
/// of them, so after a large file it does not go back to the pool.
type Lease = Box<dyn DerefMut<Target = ClientWrapper> + Send>;

async fn lease(state: &ServerState, largest: u64) -> Result<Lease, HttpError> {
    let db = state.db().await?;
    Ok(if largest > MIB {
        Box::new(Box::new(Connection::take(db)))
    } else {
        Box::new(db)
    })
}

impl<'a> Import<'a> {
    fn warn(&mut self, warning: &'static str) {
        *self.warnings.entry(warning).or_default() += 1;
    }

    /// Writes everything, ends the run and returns it.
    async fn finish(&mut self, parts: Vec<Vec<String>>) -> Result<Value, HttpError> {
        let (state, project, mark) = (self.state, self.project, self.mark);
        tokio::select! {
            result = self.write(parts) => result?,
            error = beat(state, mark) => return Err(error),
        }
        let mut db = state.db().await?;
        let transaction = db.transaction().await?;
        self.hold(&transaction).await?;
        let before = mark.done(&transaction).await?;
        let failed = marks::has_interrupted(&*transaction, self.run_id).await?;
        if failed {
            self.warn(STILL_FAILED);
        }
        if mark.kind == Kind::Replace {
            if let Some(status) = before.filter(|_| !failed) {
                runs::restore(&transaction, self.run_id, &status).await?;
            }
            let run = runs::read(&*transaction, project, self.run_id).await?;
            transaction.commit().await?;
            self.announce();
            return Ok(run);
        }
        let outcome = if failed {
            Outcome::Failed
        } else {
            Outcome::Completed
        };
        let ended = runs::end(&transaction, project, self.run_id, outcome).await?;
        transaction.commit().await?;
        drop(db);
        self.announce();
        Ok(ended.announce(state))
    }

    /// Tells those who watch the project about the results.
    fn announce(&self) {
        let events = &self.state.events;
        events.publish(RunEventKind::NewResults, self.project, self.run_id);
        if self.mark.kind != Kind::New {
            events.publish(RunEventKind::Updated, self.project, self.run_id);
        }
    }

    async fn write(&mut self, parts: Vec<Vec<String>>) -> Result<(), HttpError> {
        for part in parts {
            self.write_part(part).await?;
        }
        if self.mark.kind != Kind::New {
            self.fill_older().await?;
        }
        Ok(())
    }

    /// Locks what a write needs, after a new check of the role.
    async fn hold(&self, transaction: &Transaction<'_>) -> Result<(), HttpError> {
        let (project, role) = (self.project, ProjectRole::Maintainer);
        project::confirm_active(transaction, self.user, project, role).await?;
        // `give_up` and `sweep` take the locks in the same order.
        let goes_on = lock_run(transaction, project, self.run_id, "KEY SHARE").await?
            && self.mark.renew(transaction).await?;
        goes_on.then_some(()).ok_or_else(interrupted)
    }

    async fn write_part(&mut self, files: Vec<String>) -> Result<(), HttpError> {
        let state = self.state;
        let _turn = state.imports.parts.acquire().await;
        let report = self.report.clone();
        let read = spawn_blocking(move || {
            let results = files.iter().map(|file| read_result(&report, file));
            results.collect::<Vec<_>>()
        });
        let mut results = Vec::new();
        for result in read.await.map_err(HttpError::internal)? {
            match result {
                Ok(result) => results.push(result),
                // A file of a directory has changed since the survey.
                Err(warning) => self.warn(warning),
            }
        }

        let batch = self.writer.batch();
        let references = results.iter().flat_map(|result| &result.files);
        let mut stored = self.store(&batch, references.collect()).await?;

        let largest = largest(&stored);
        let _memory = self.room(largest).await;
        let mut db = lease(state, largest).await?;
        let transaction = db.transaction().await?;
        self.hold(&transaction).await?;
        let unused = self.delete_replaced(&transaction, &results).await?;
        let statements = Statements {
            step: transaction.prepare_cached(INSERT_STEP).await?,
            attachment: transaction.prepare_cached(INSERT_ATTACHMENT).await?,
        };
        let mut ids = Vec::with_capacity(results.len());
        for result in &results {
            let inserted = self.insert(&transaction, &statements, result, &mut stored);
            ids.push(inserted.await?);
        }
        self.mark.wrote(&transaction, &ids).await?;
        batch.commit(transaction).await?;
        drop(db);
        self.results += ids.len();
        storage::discard(state, unused);
        Ok(())
    }

    /// Room in the memory for the largest file that [`Import::content`] reads.
    async fn room(&self, largest: u64) -> Option<SemaphorePermit<'a>> {
        if largest == 0 {
            return None;
        }
        let size = u32::try_from(largest * u64::from(COPIES) / MIB + 1).unwrap_or(MEMORY);
        let room = self.state.imports.memory.acquire_many(size.min(MEMORY));
        room.await.ok()
    }

    /// Stores each file once and returns them by their name in the report.
    async fn store(
        &mut self,
        batch: &Batch,
        references: Vec<&FileRef>,
    ) -> Result<HashMap<String, Stored>, HttpError> {
        let mut wanted: BTreeMap<&str, (u64, Category, &str)> = BTreeMap::new();
        for file in references {
            let source = file.source.as_str();
            if wanted.contains_key(source) || self.without_content.contains(source) {
                continue;
            }
            let Some(size) = self.report.size(source) else {
                self.warn(MISSING);
                continue;
            };
            let refusal = if size > MAX_FILE {
                Some(TOO_LARGE)
            } else if size > self.left {
                Some(TOO_MUCH)
            } else {
                None
            };
            if let Some(warning) = refusal {
                self.warn(warning);
                self.without_content.insert(source.to_owned());
                continue;
            }
            self.left -= size;
            wanted.insert(source, (size, file.category(), &file.content_type));
        }
        let saving: Vec<_> = wanted
            .into_iter()
            .map(|(source, (size, category, content_type))| {
                save(
                    self.state,
                    self.report.clone(),
                    batch,
                    self.run_id,
                    SavedAs {
                        source: source.to_owned(),
                        size,
                        category,
                        content_type,
                    },
                )
            })
            .collect();
        let saving = stream::iter(saving).buffer_unordered(PARALLEL_FILES);
        let mut stored = HashMap::new();
        for (source, saved) in saving.collect::<Vec<_>>().await {
            match saved? {
                Ok(saved) => {
                    let has_row = false;
                    stored.insert(source, Stored { saved, has_row });
                }
                Err(warning) => {
                    self.warn(warning);
                    self.without_content.insert(source);
                }
            }
        }
        Ok(stored)
    }

    /// Deletes the old results of the tests in this part, and returns the objects
    /// that nothing needs after the commit.
    async fn delete_replaced(
        &mut self,
        transaction: &Transaction<'_>,
        results: &[TestResult],
    ) -> Result<Vec<ObjectLocation>, HttpError> {
        let mut tests = BTreeMap::new();
        for result in results {
            if let Some(places) = self.replaced.remove(&allure::checksum(&result.name)) {
                tests.insert(result.name.as_str(), places);
            }
        }
        if tests.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<&str> = tests.keys().copied().collect();
        let rows = transaction
            .query(
                r#"
            SELECT id::text, name, labels::text, parameters::text FROM public.test_result
            WHERE "testRunId" = $1 AND name = ANY($2) FOR UPDATE
        "#,
                &[&self.run_id, &names],
            )
            .await?;
        let mut old: BTreeMap<String, (Vec<String>, Vec<Place>)> = BTreeMap::new();
        for row in &rows {
            let json = |column: usize| {
                let text: Option<&str> = row.get(column);
                text.and_then(|text| serde_json::from_str::<Value>(text).ok())
            };
            let (ids, places) = old.entry(row.get(1)).or_default();
            ids.push(row.get(0));
            places.push(Place::stored(json(2).as_ref(), json(3).as_ref()));
        }
        let mut doomed = Vec::new();
        for (name, (ids, places)) in &old {
            let new = tests
                .get(name.as_str())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let replaced = allure::replaced(places, new);
            doomed.extend(replaced.into_iter().map(|index| ids[index].clone()));
        }
        delete_results(transaction, &doomed).await
    }

    /// Writes a result with everything in it and returns its id.
    async fn insert(
        &mut self,
        transaction: &Transaction<'_>,
        statements: &Statements,
        result: &TestResult,
        stored: &mut HashMap<String, Stored>,
    ) -> Result<String, HttpError> {
        let time_zone = || "UTC".to_owned();
        let owner = match &result.test_case {
            Some((id, identity)) => {
                let name = allure::short_name(&result.name);
                let (project, name) = (self.project, Some(name.as_str()));
                Some(test_case_ids::observe(transaction, project, id, identity, name).await?)
            }
            None => None,
        };
        let row = ResultInput {
            project_id: self.project.to_owned(),
            run_id: self.run_id,
            // Results that start together stay in the order of the report.
            id: Uuid::now_v7().to_string(),
            uuid: result.uuid.clone(),
            name: result.name.clone(),
            status: result.status.to_owned(),
            start_time: result.start.clone(),
            end_time: result.end.clone(),
            labels_json: result.labels_json(owner.as_deref()),
            parameters_json: result.parameters.as_ref().map(Value::to_string),
            time_zone: time_zone(),
        };
        let inserted = insert_result(transaction, &row).await?;
        let result_id = inserted.ok_or_else(interrupted)?;

        // The steps of one level do not wait for each other.
        let mut steps: Vec<String> = vec![String::new(); result.steps.len()];
        for level in levels(&result.steps) {
            let inserts = level.iter().map(|&index| {
                let step = &result.steps[index];
                let row = StepInput {
                    project_id: self.project.to_owned(),
                    run_id: self.run_id,
                    result_id: result_id.clone(),
                    parent_step_id: step.parent.map(|parent| steps[parent].clone()),
                    name: step.name.clone(),
                    status: step.status.clone(),
                    stage: step.stage.clone(),
                    start_time: step.start.clone(),
                    end_time: step.end.clone(),
                    status_details_json: step.details.as_ref().map(Value::to_string),
                    parameters_json: Some(step.parameters.to_string()),
                    time_zone: time_zone(),
                };
                async move { insert_step_with(transaction, &statements.step, &row).await }
            });
            let inserted = try_join_all(inserts).await?;
            for (index, id) in level.into_iter().zip(inserted) {
                steps[index] = id.ok_or_else(interrupted)?;
            }
        }

        for file in &result.files {
            let mut again = Vec::new();
            let content = match stored.get_mut(&file.source) {
                Some(stored) => self.content(&file.source, stored, &mut again).await?,
                None => AttachmentContent::default(),
            };
            let row = NewAttachment {
                id: &Uuid::now_v7().to_string(),
                project_id: self.project,
                run_id: self.run_id,
                result_id: &result_id,
                step_id: file.step.map(|step| steps[step].as_str()),
                name: &file.name,
                content_type: &file.content_type,
                source: &file.source,
                content,
            };
            let statement = &statements.attachment;
            let inserted = insert_attachment_with(transaction, statement, &row).await?;
            inserted.ok_or_else(interrupted)?;
        }
        Ok(result_id)
    }

    /// The content columns of one more row with this file. `again` gets the bytes
    /// that are not in memory.
    async fn content<'s>(
        &mut self,
        source: &str,
        stored: &'s mut Stored,
        again: &'s mut Vec<u8>,
    ) -> Result<AttachmentContent<'s>, HttpError> {
        let first = !mem::replace(&mut stored.has_row, true);
        let saved = &stored.saved;
        if saved.location.is_some() {
            return Ok(saved.into());
        }
        let size = saved.size as u64;
        if !first && size > self.left {
            self.warn(TOO_MUCH);
            return Ok(AttachmentContent::default());
        }
        if !first {
            self.left -= size;
        }
        if saved.content.is_some() {
            return Ok(saved.into());
        }
        let (report, name) = (self.report.clone(), source.to_owned());
        let checksum = saved.checksum.clone();
        let read = spawn_blocking(move || {
            let content = report.read(&name, MAX_FILE).map_err(warning)?;
            let found = hex(digest::digest(&digest::SHA256, &content).as_ref());
            // A file of a directory can change.
            (found == checksum).then_some(content).ok_or(UNREADABLE)
        });
        match read.await.map_err(HttpError::internal)? {
            Ok(content) => {
                *again = content;
                Ok(AttachmentContent {
                    bytes: Some(again),
                    ..saved.into()
                })
            }
            Err(warning) => {
                self.warn(warning);
                Ok(AttachmentContent::default())
            }
        }
    }

    /// A report can come in several uploads, and a result before its files. Fills
    /// the rows of the run that wait for a file of this upload. It never changes
    /// content that is there, and takes only names that are unique.
    async fn fill_older(&mut self) -> Result<(), HttpError> {
        let state = self.state;
        let waiting = {
            let names = self.report.attachments().filter(|name| {
                let id = name.get(..36).and_then(|id| Uuid::try_parse(id).ok());
                id.is_some() && !self.without_content.contains(*name)
            });
            let names: Vec<&str> = names.collect();
            if names.is_empty() {
                return Ok(());
            }
            let db = state.db().await?;
            db.query(
                r#"
                SELECT attachment.id::text, attachment.name, attachment.type, attachment.source
                FROM public.test_attachment AS attachment
                LEFT JOIN public.test_step AS step ON step.id = attachment."stepId"
                JOIN public.test_result AS result
                    ON result.id = COALESCE(attachment."testResultId", step."testResultId")
                WHERE result."testRunId" = $1 AND attachment.source = ANY($2)
                    AND attachment.content IS NULL AND attachment."objectKey" IS NULL
                ORDER BY attachment.source
            "#,
                &[&self.run_id, &names],
            )
            .await?
        };
        let waiting: Vec<(String, FileRef)> = waiting
            .iter()
            .map(|row| {
                let text = |column| row.get::<_, Option<String>>(column).unwrap_or_default();
                let (name, source) = (text(1), text(3));
                let file = FileRef {
                    step: None,
                    content_type: allure::content_type_of(&text(2), &name, &source),
                    name,
                    source,
                };
                (row.get(0), file)
            })
            .collect();
        // A file can be large, so there are only a few of them in one transaction.
        for rows in waiting.chunks(PARALLEL_FILES) {
            let _turn = state.imports.parts.acquire().await;
            let batch = self.writer.batch();
            let files = rows.iter().map(|(_, file)| file).collect();
            let mut stored = self.store(&batch, files).await?;
            let largest = largest(&stored);
            let _memory = self.room(largest).await;
            let mut db = lease(state, largest).await?;
            let transaction = db.transaction().await?;
            self.hold(&transaction).await?;
            let mut used = BTreeSet::new();
            for (id, file) in rows {
                let mut again = Vec::new();
                let Some(stored) = stored.get_mut(&file.source) else {
                    continue;
                };
                let content = self.content(&file.source, stored, &mut again).await?;
                if fill(&transaction, id, &content).await? {
                    used.insert(&file.source);
                }
            }
            batch.commit(transaction).await?;
            drop(db);
            // Another import was faster.
            let unused = stored.iter().filter(|(source, _)| !used.contains(source));
            let unused = unused.filter_map(|(_, stored)| stored.saved.location.clone());
            storage::discard(state, unused.collect());
        }
        Ok(())
    }
}

/// The size of the largest file that goes into the database and is not in memory.
fn largest(stored: &HashMap<String, Stored>) -> u64 {
    let saved = stored.values().map(|stored| &stored.saved);
    let read = saved.filter(|saved| saved.location.is_none() && saved.content.is_none());
    read.map(|saved| saved.size as u64).max().unwrap_or(0)
}

/// The indexes of the steps, from the top level down. A level keeps the order of
/// the report.
fn levels(steps: &[Step]) -> Vec<Vec<usize>> {
    let (mut levels, mut depths): (Vec<Vec<usize>>, Vec<usize>) = (Vec::new(), Vec::new());
    for (index, step) in steps.iter().enumerate() {
        let depth = step.parent.map_or(0, |parent| depths[parent] + 1);
        depths.push(depth);
        if levels.len() == depth {
            levels.push(Vec::new());
        }
        levels[depth].push(index);
    }
    levels
}

struct SavedAs<'a> {
    source: String,
    size: u64,
    category: Category,
    content_type: &'a str,
}

/// Reads a file of the report and stores it. The inner error is a warning.
async fn save(
    state: &ServerState,
    report: Arc<Report>,
    batch: &Batch,
    run_id: i32,
    file: SavedAs<'_>,
) -> (String, Result<Result<Saved, &'static str>, HttpError>) {
    let SavedAs {
        source,
        size,
        category,
        content_type,
    } = file;
    // The size is at most `MAX_FILE`, so it fits.
    let memory = u32::try_from(size / MIB + 1).unwrap_or(u32::MAX);
    let _memory = state.imports.memory.acquire_many(memory).await;
    let name = source.clone();
    let read = spawn_blocking(move || report.read(&name, MAX_FILE).map_err(warning)).await;
    let content = match read {
        Ok(Ok(content)) => content,
        Ok(Err(warning)) => return (source, Ok(Err(warning))),
        Err(error) => return (source, Err(HttpError::internal(error))),
    };
    let new = NewContent {
        category,
        folder: &run_id.to_string(),
        file_name: &source,
        content_type,
        bytes: content.into(),
    };
    let mut saved = batch.save(new).await;
    saved.content = saved.content.filter(|content| content.len() <= KEPT);
    (source, Ok(Ok(saved)))
}

/// Puts content into a row that has none.
async fn fill(
    transaction: &Transaction<'_>,
    id: &str,
    content: &AttachmentContent<'_>,
) -> Result<bool, HttpError> {
    if content.bytes.is_none() && content.object_key.is_none() {
        return Ok(false);
    }
    let filled = transaction
        .execute(
            r#"
        UPDATE public.test_attachment SET content = $2, "storageType" = $3,
            "storageConnectionId" = $4, "storageBucket" = $5, "objectKey" = $6, size = $7,
            checksum = $8
        WHERE id = $1::text::uuid AND content IS NULL AND "objectKey" IS NULL
    "#,
            &[
                &id,
                &content.bytes,
                &content.storage_type,
                &content.connection_id,
                &content.bucket,
                &content.object_key,
                &content.size,
                &content.checksum,
            ],
        )
        .await?;
    Ok(filled > 0)
}

/// Deletes results with everything in them, and returns the objects that nothing
/// needs after the commit.
async fn delete_results(
    transaction: &Transaction<'_>,
    ids: &[String],
) -> Result<Vec<ObjectLocation>, HttpError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let unused = storage::objects_of_results(transaction, ids).await?;
    let delete = "DELETE FROM public.test_result WHERE id = ANY($1::text[]::uuid[])";
    transaction.execute(delete, &[&ids]).await?;
    Ok(unused)
}

/// Cleans up after an import that has failed, so that the client can try again. A
/// new run is failed, and another one loses the results that were added. Replaced
/// results do not come back, so a run with only a part of the new ones is failed.
pub(super) async fn give_up(
    state: &ServerState,
    project: &str,
    mark: &Mark,
) -> Result<(), HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    lock_run(&transaction, project, mark.run_id, "UPDATE").await?;
    // If not, `sweep` was faster, or the import is done and only the answer to its
    // commit was lost.
    if !mark.renew(&*transaction).await? {
        return Ok(());
    }
    let is_partial = mark.kind == Kind::Replace && !mark.written(&transaction).await?.is_empty();
    let rest = clean(&transaction, mark, is_partial).await?;
    settle(state, transaction, project, mark.run_id, rest).await
}

/// What the end of an import leaves to do.
#[derive(Default)]
struct Rest {
    /// Nothing needs these after the commit.
    unused: Vec<ObjectLocation>,
    fails: bool,
    /// The run was there before the import.
    updates: bool,
}

/// Removes what an import has left. One that `is_partial` stays visible, unless
/// its run was new and is failed for good.
async fn clean(
    transaction: &Transaction<'_>,
    mark: &Mark,
    is_partial: bool,
) -> Result<Rest, HttpError> {
    let is_new = mark.kind == Kind::New;
    let unused = if mark.kind == Kind::Add {
        delete_results(transaction, &mark.written(transaction).await?).await?
    } else {
        Vec::new()
    };
    if is_partial && !is_new {
        mark.interrupt(transaction).await?;
    } else {
        mark.remove(transaction).await?;
    }
    Ok(Rest {
        unused,
        fails: is_new || is_partial,
        updates: !is_new,
    })
}

/// Nobody is notified about a run that has failed, but those who watch the project
/// see it.
async fn settle(
    state: &ServerState,
    transaction: deadpool_postgres::Transaction<'_>,
    project: &str,
    run_id: i32,
    rest: Rest,
) -> Result<(), HttpError> {
    let ended = if rest.fails {
        Some(runs::end(&transaction, project, run_id, Outcome::Failed).await?)
    } else {
        None
    };
    transaction.commit().await?;
    storage::discard(state, rest.unused);
    if rest.updates {
        state.events.publish(RunEventKind::Updated, project, run_id);
    }
    if let Some(ended) = ended {
        ended.announce(state);
    }
    Ok(())
}

/// Cleans up after imports that have stopped with their server.
pub async fn watch(state: ServerState) {
    let mut timer = interval(SWEEP);
    loop {
        timer.tick().await;
        // The error is in the log. The next round tries again.
        let _ = sweep(&state).await;
    }
}

pub(super) async fn sweep(state: &ServerState) -> Result<(), HttpError> {
    let mut last = 0;
    loop {
        let mut db = state.db().await?;
        let transaction = db.transaction().await?;
        let Some((run_id, project)) = marks::next_abandoned(&transaction, last).await? else {
            return Ok(());
        };
        last = run_id;
        let mut all = Rest::default();
        for (mark, repeated) in marks::abandoned(&transaction, run_id).await? {
            let mut rest = clean(&transaction, &mark, !repeated).await?;
            all.unused.append(&mut rest.unused);
            all.fails |= rest.fails;
            all.updates |= rest.updates;
        }
        if all.fails {
            eprintln!("An import into run {run_id} was interrupted, so the run has failed");
        }
        settle(state, transaction, &project, run_id, all).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_is_small_unless_one_result_is_large() {
        let result = |name: usize, cost, files, rows| Surveyed {
            file: name.to_string(),
            name: [0; 32],
            cost,
            files,
            rows,
        };
        let sizes = |results| divide(results).iter().map(Vec::len).collect::<Vec<_>>();
        let many = (0..250).map(|n| result(n, 1, 0, 1)).collect();
        assert_eq!(sizes(many), [100, 100, 50]);
        let mixed = vec![
            result(0, 1, 0, 1),
            result(1, PART_COST + 1, 0, 1),
            result(2, 1, 60 * MIB, 1),
            result(3, 1, 5 * MIB, 1),
            result(4, 1, 0, 9000),
            result(5, 1, 0, 1000),
            result(6, 1, 0, 1000),
        ];
        assert_eq!(sizes(mixed), [1, 1, 1, 1, 1, 2]);
        assert!(sizes(Vec::new()).is_empty());
    }
}
