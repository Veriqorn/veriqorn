//! Reruns of tests: a job with one item per selected test, and the request to CI
//! or to a rerun agent that starts it.
//!
//! The job row is also the outbox of that request. The handler commits the job as
//! `pending`, claims it (`sending`) and only then sends it, so a job that a
//! stopped server never sent is sent by the [`worker`] of the next one, and a
//! job whose sending was interrupted is reported as failed instead of sent twice.
//!
//! The headers of an execution profile are secrets. They are read from the
//! settings when the request is sent and are never stored in a job or logged.

mod command;

use crate::server::{
    auth::{
        ProjectMaintainer, ProjectViewer,
        project::{self, ProjectRole},
    },
    error::HttpError,
    http::{JsonBody, Reply, ok},
    routes::Routes,
    state::ServerState,
    timestamps, validation,
};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, header},
};
use command::{render, selection};
use http_body_util::{BodyExt, Limited};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{collections::HashSet, time::Duration};
use tokio_postgres::{GenericClient, Transaction};
use uuid::Uuid;

const FRAMEWORKS: &[&str] = &["playwright", "junit", "testng"];
const EXECUTION_MODES: &[&str] = &["ci-webhook", "agent"];
const TRIGGER_MODES: &[&str] = &["tests_only", "full_pipeline"];
const SELECTION_MODES: &[&str] = &["single", "selected", "failed_or_broken"];
const SELECTOR_KINDS: &[&str] = &["allureId", "frameworkId", "historyId", "testName"];
const STATUSES: &[&str] = &["queued", "running", "completed", "failed", "canceled"];

/// The width of `test_rerun_job_item."selectorValue"`.
const SELECTOR_LENGTH: usize = 400;
/// The width of `test_rerun_job."executionProfileId"`.
const PROFILE_ID_LENGTH: usize = 64;

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const ANSWER_LIMIT: usize = 64 * 1024;
const WORKER_PERIOD: Duration = Duration::from_secs(5);

/// A `pending` job younger than this belongs to the request that made it.
const PENDING_GRACE: &str = "10 seconds";
/// Longer than any sending, so the process of an older claim is gone.
const CLAIM_LIFETIME: &str = "2 minutes";

const INTERRUPTED: &str = "Sending the rerun was interrupted. CI or the agent may have received it; \
     check there before you start it again.";
const ARCHIVED: &str = "The project was archived before the rerun was sent";
const UNSAFE_COMMAND: &str = "The command template takes only test names without spaces and special \
     characters. Use an ordinary command such as npx playwright test --grep \
     \"{{selectorExpression}}\", without another shell, a pipe or a redirection, or let the runner \
     read the arguments from args or commandArgs.";

pub fn routes() -> Routes {
    const JOB: &str = "/api/v1/projects/{projectId}/reruns/{rerunJobId}";
    Routes::default()
        .post("/api/v1/projects/{projectId}/runs/{runId}/rerun", create)
        .get(JOB, read)
        .post(
            "/api/v1/projects/{projectId}/reruns/{rerunJobId}/cancel",
            cancel,
        )
        .post(
            "/api/v1/projects/{projectId}/reruns/{rerunJobId}/status",
            update_status,
        )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Selector {
    kind: &'static str,
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    test_result_id: Option<String>,
}

/// The body of a new rerun.
struct Input {
    selectors: Vec<Selector>,
    framework: Option<&'static str>,
    trigger_mode: Option<&'static str>,
    selection_mode: Option<&'static str>,
    profile_id: Option<String>,
    metadata: Option<Value>,
}

fn invalid(message: &'static str) -> HttpError {
    HttpError::bad_request("RERUN_VALIDATION", message)
}

fn job_not_found() -> HttpError {
    HttpError::not_found("RERUN_NOT_FOUND", "Rerun job not found")
}

fn parent_not_found() -> HttpError {
    HttpError::not_found("RERUN_PARENT_NOT_FOUND", "Parent run not found")
}

/// An optional text field that must be one of `options`. Like Bun, a value of
/// another type counts as absent.
fn choice(
    body: &Value,
    name: &str,
    options: &[&'static str],
    message: &'static str,
) -> Result<Option<&'static str>, HttpError> {
    let Some(value) = body[name].as_str() else {
        return Ok(None);
    };
    options
        .iter()
        .find(|option| **option == value)
        .map(|option| Some(*option))
        .ok_or_else(|| invalid(message))
}

fn read_selector(entry: &Value) -> Result<Option<Selector>, HttpError> {
    let Some(entry) = entry.as_object() else {
        return Ok(None);
    };
    let kind = match entry.get("kind") {
        None | Some(Value::Null) => Some("testName"),
        Some(kind) => SELECTOR_KINDS
            .iter()
            .copied()
            .find(|known| kind.as_str() == Some(*known)),
    };
    let value = match entry.get("value") {
        Some(Value::String(value)) => value.trim().to_owned(),
        Some(Value::Number(value)) => value.to_string(),
        _ => String::new(),
    };
    let (Some(kind), false) = (kind, value.is_empty()) else {
        return Ok(None);
    };
    // A line break would start another command in the rendered one.
    if value.chars().count() > SELECTOR_LENGTH || value.chars().any(char::is_control) {
        return Err(invalid(
            "A selector must be a single line of at most 400 characters",
        ));
    }
    let test_result_id = entry
        .get("testResultId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(|id| Uuid::parse_str(id).map(|id| id.to_string()))
        .transpose()
        .map_err(|_| invalid("testResultId must be a UUID"))?;
    Ok(Some(Selector {
        kind,
        value,
        test_result_id,
    }))
}

fn read_input(body: &Value) -> Result<Input, HttpError> {
    let selectors = body["selectors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| read_selector(entry).transpose())
        .collect::<Result<Vec<_>, _>>()?;
    if selectors.is_empty() {
        return Err(invalid("At least one rerun selector is required"));
    }
    Ok(Input {
        selectors,
        framework: choice(body, "framework", FRAMEWORKS, "Unknown framework")?,
        trigger_mode: choice(body, "triggerMode", TRIGGER_MODES, "Unknown trigger mode")?,
        selection_mode: choice(
            body,
            "selectionMode",
            SELECTION_MODES,
            "Unknown selection mode",
        )?,
        profile_id: body["executionProfileId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        metadata: Some(&body["metadata"])
            .filter(|metadata| metadata.is_object())
            .cloned(),
    })
}

/// An execution profile of the setting `testRerunProfiles:<project>`.
struct Profile {
    id: String,
    framework: &'static str,
    execution_mode: &'static str,
    trigger_mode: &'static str,
    command_template: String,
    ci_trigger_url: String,
    ci_headers: Map<String, Value>,
    enabled: bool,
}

#[derive(Default)]
struct Profiles {
    active: Option<String>,
    list: Vec<Profile>,
}

impl Profile {
    /// `None` for a profile that lacks an id, a name or a command.
    fn parse(value: &Value) -> Option<Self> {
        let text = |name: &str| {
            let value = match &value[name] {
                Value::String(text) => text.trim().to_owned(),
                Value::Number(number) => number.to_string(),
                _ => String::new(),
            };
            (!value.is_empty()).then_some(value)
        };
        let one_of = |name: &str, options: &[&'static str]| {
            options
                .iter()
                .copied()
                .find(|option| value[name].as_str() == Some(*option))
                .unwrap_or(options[0])
        };
        text("name")?;
        Some(Self {
            id: text("id")?,
            framework: one_of("framework", FRAMEWORKS),
            execution_mode: one_of("executionMode", EXECUTION_MODES),
            trigger_mode: one_of("triggerMode", TRIGGER_MODES),
            command_template: text("commandTemplate")?,
            ci_trigger_url: text("ciTriggerUrl").unwrap_or_default(),
            ci_headers: value["ciHeaders"].as_object().cloned().unwrap_or_default(),
            enabled: value["enabled"] != false,
        })
    }
}

impl Profiles {
    fn parse(raw: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return Self::default();
        };
        let list = value["profiles"].as_array().into_iter().flatten();
        Self {
            active: value["activeProfileId"]
                .as_str()
                .map(|id| id.trim().to_owned()),
            list: list.filter_map(Profile::parse).collect(),
        }
    }

    async fn load(db: &impl GenericClient, project_id: &str) -> Result<Self, HttpError> {
        let row = db
            .query_opt(
                "SELECT value FROM public.settings WHERE key = $1",
                &[&format!("testRerunProfiles:{project_id}")],
            )
            .await?;
        Ok(row.map_or_else(Self::default, |row| Self::parse(row.get(0))))
    }

    fn find(&self, id: &str) -> Option<&Profile> {
        self.list.iter().find(|profile| profile.id == id)
    }

    /// The profile of a new job: the requested one, else the active one, else one
    /// of the framework, else the first enabled one. A project without profiles
    /// has none.
    fn resolve(
        &self,
        requested: Option<&str>,
        framework: Option<&str>,
    ) -> Result<Option<&Profile>, HttpError> {
        let profile = match requested {
            // Running another profile than the named one would start another CI.
            Some(id) => Some(self.find(id).ok_or_else(|| {
                HttpError::bad_request(
                    "RERUN_PROFILE_NOT_FOUND",
                    "Rerun execution profile not found",
                )
            })?),
            None => self
                .active
                .as_deref()
                .and_then(|id| self.find(id))
                .or_else(|| {
                    self.list
                        .iter()
                        .find(|profile| Some(profile.framework) == framework)
                })
                .or_else(|| self.list.iter().find(|profile| profile.enabled))
                .or_else(|| self.list.first()),
        };
        if let Some(profile) = profile {
            if !profile.enabled {
                return Err(HttpError::bad_request(
                    "RERUN_PROFILE_DISABLED",
                    "Selected rerun execution profile is disabled",
                ));
            }
            if profile.id.chars().count() > PROFILE_ID_LENGTH {
                return Err(invalid("The id of the execution profile is too long"));
            }
        }
        let enabled = self.list.iter().filter(|profile| profile.enabled);
        if enabled
            .map(|profile| profile.framework)
            .collect::<HashSet<_>>()
            .len()
            > 1
        {
            return Err(HttpError::bad_request(
                "RERUN_MULTIPLE_FRAMEWORKS",
                "Project rerun settings must use one framework per project",
            ));
        }
        Ok(profile)
    }
}

/// A Java test filter has no escaping of its own. The command is quoted for a
/// POSIX shell, and this also holds where a runner reads it in another way.
fn check_java_selectors(framework: &str, selectors: &[Selector]) -> Result<(), HttpError> {
    let breaks_quotes = |value: &str| {
        ["\"", "`", "$(", "${"]
            .iter()
            .any(|part| value.contains(part))
    };
    if framework != "playwright"
        && selectors
            .iter()
            .any(|selector| breaks_quotes(&selector.value))
    {
        return Err(invalid(
            "A Java selector must not contain quotes or shell substitutions",
        ));
    }
    Ok(())
}

async fn create(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    Path((_, run_id)): Path<(String, String)>,
    request: Request,
) -> Result<Reply, HttpError> {
    let body = JsonBody::optional(request, &state)
        .await?
        .unwrap_or_else(|| json!({}));
    let run_id = validation::row_id(
        &run_id,
        || invalid("Invalid parent run id"),
        parent_not_found,
    )?;
    let input = read_input(&body)?;
    let project_id = &access.project_id;

    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project_id, role).await?;
    transaction
        .query_opt(
            r#"
        SELECT 1 FROM public.test_run
        WHERE id = $1 AND ("projectId" = $2 OR ($2 = 'default' AND "projectId" IS NULL))
    "#,
            &[&run_id, project_id],
        )
        .await?
        .ok_or_else(parent_not_found)?;
    let profiles = Profiles::load(&*transaction, project_id).await?;
    let profile = profiles.resolve(input.profile_id.as_deref(), input.framework)?;
    let framework = profile
        .map(|profile| profile.framework)
        .or(input.framework)
        .unwrap_or("playwright");
    check_java_selectors(framework, &input.selectors)?;

    let execution_mode = profile.map_or("ci-webhook", |profile| profile.execution_mode);
    let trigger_mode = input
        .trigger_mode
        .or(profile.map(|profile| profile.trigger_mode))
        .unwrap_or("tests_only");
    let selection_mode = input
        .selection_mode
        .unwrap_or(if input.selectors.len() == 1 {
            "single"
        } else {
            "selected"
        });
    let selectors = serde_json::to_value(&input.selectors).map_err(HttpError::internal)?;
    if let Some(profile) = profile {
        let stored = selectors.as_array().map_or(&[][..], Vec::as_slice);
        let (expression, arguments) = selection(framework, stored);
        render(&profile.command_template, &expression, &arguments)
            .ok_or_else(|| HttpError::bad_request("RERUN_UNSAFE_COMMAND", UNSAFE_COMMAND))?;
    }
    let job_id: String = transaction
        .query_one(
            r#"
        INSERT INTO public.test_rerun_job ("parentRunId", "projectId", "requestedByUserId",
            framework, "executionMode", "selectionMode", "triggerMode", "executionProfileId",
            selectors, metadata, "dispatchState")
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
        RETURNING id::text
    "#,
            &[
                &run_id,
                project_id,
                &access.user.id.to_string(),
                &framework,
                &execution_mode,
                &selection_mode,
                &trigger_mode,
                &profile.map(|profile| profile.id.as_str()),
                &selectors,
                &input.metadata,
                &profile.map(|_| "pending"),
            ],
        )
        .await?
        .get(0);
    transaction
        .execute(
            r#"
        INSERT INTO public.test_rerun_job_item
            ("rerunJobId", "selectorKind", "selectorValue", "testResultId")
        SELECT $1::text::uuid, item.kind, item.value, item."testResultId"
        FROM json_to_recordset($2) AS item(kind text, value text, "testResultId" uuid)
    "#,
            &[&job_id, &selectors],
        )
        .await?;
    let sends = profile.is_some();
    transaction.commit().await?;
    // Sending is slow and takes connections of its own.
    drop(db);

    if sends {
        // The task goes on when the client leaves, so the outcome is recorded.
        let server = state.clone();
        let id = job_id.clone();
        let sending = tokio::spawn(async move {
            if let Err(error) = dispatch(&server, &id).await {
                eprintln!("Unable to send rerun job {id}: {error}");
            }
        });
        // The job exists now, so the answer is its state whatever happened.
        let _ = sending.await;
    }
    let db = state.db().await?;
    Ok(ok(load_job(&**db, project_id, &job_id).await?))
}

/// What one request to CI or to the agent needs.
struct Claim {
    project_id: String,
    parent_run_id: i32,
    framework: String,
    execution_mode: String,
    trigger_mode: String,
    profile_id: String,
    selectors: Value,
}

/// How the request ended.
struct Outcome {
    status: &'static str,
    message: Option<String>,
    command: Option<String>,
    external_run_id: Option<String>,
}

impl Outcome {
    fn new(status: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            message: Some(message.into()),
            command: None,
            external_run_id: None,
        }
    }
}

/// Sends a `pending` job, unless another task has taken it.
async fn dispatch(state: &ServerState, job_id: &str) -> Result<(), HttpError> {
    let Some(claim) = claim(state, job_id).await? else {
        return Ok(());
    };
    match deliver(state, &claim).await {
        Ok(outcome) => record(state, job_id, outcome).await,
        // Nothing was sent, so the job can be taken again.
        Err(error) => {
            state
                .db()
                .await?
                .execute(
                    r#"
                UPDATE public.test_rerun_job
                SET "dispatchState" = 'pending', "dispatchClaimedAt" = NULL
                WHERE id = $1::text::uuid AND "dispatchState" = 'sending'
            "#,
                    &[&job_id],
                )
                .await?;
            Err(error)
        }
    }
}

/// Takes a job for sending. The claim is committed before anything is sent, and
/// only one caller gets it.
async fn claim(state: &ServerState, job_id: &str) -> Result<Option<Claim>, HttpError> {
    let row = state
        .db()
        .await?
        .query_opt(
            r#"
        UPDATE public.test_rerun_job AS job
        SET "dispatchState" = 'sending', "dispatchClaimedAt" = now()
        FROM public.project AS project
        WHERE job.id = $1::text::uuid AND job."dispatchState" = 'pending'
          AND job.status = 'queued'
          AND project.id = job."projectId" AND NOT project."isArchived"
        RETURNING job."projectId", job."parentRunId", job.framework, job."executionMode",
            job."triggerMode", COALESCE(job."executionProfileId", ''), job.selectors
    "#,
            &[&job_id],
        )
        .await?;
    Ok(row.map(|row| Claim {
        project_id: row.get(0),
        parent_run_id: row.get(1),
        framework: row.get(2),
        execution_mode: row.get(3),
        trigger_mode: row.get(4),
        profile_id: row.get(5),
        selectors: row.get(6),
    }))
}

/// Sends the request. An error means that nothing was sent.
async fn deliver(state: &ServerState, claim: &Claim) -> Result<Outcome, HttpError> {
    let profiles = {
        let db = state.db().await?;
        Profiles::load(&**db, &claim.project_id).await?
    };
    let Some(profile) = profiles
        .find(&claim.profile_id)
        .filter(|profile| profile.enabled)
    else {
        return Ok(Outcome::new(
            "failed",
            "The execution profile is no longer available",
        ));
    };
    let selectors = claim.selectors.as_array().map_or(&[][..], Vec::as_slice);
    let (expression, arguments) = selection(&claim.framework, selectors);
    // The template may have changed since the job was made.
    let Some(command) = render(&profile.command_template, &expression, &arguments) else {
        return Ok(Outcome::new("failed", UNSAFE_COMMAND));
    };
    let mut payload = json!({
        "projectId": claim.project_id,
        "parentRunId": claim.parent_run_id,
        "executionProfileId": profile.id,
        "framework": claim.framework,
        "command": command,
        "selectors": claim.selectors,
    });

    let agent = claim.execution_mode == "agent";
    let (target, url) = if agent {
        payload["args"] = json!(arguments);
        let endpoint = state.config.rerun_agent_endpoint.as_deref();
        ("Agent", endpoint.unwrap_or_default())
    } else {
        payload["commandArgs"] = json!(arguments);
        payload["triggerMode"] = json!(claim.trigger_mode);
        ("CI webhook", profile.ci_trigger_url.as_str())
    };
    let mut outcome = if url.is_empty() {
        Outcome::new(
            "queued",
            if agent {
                "Agent endpoint is not configured (TEST_RERUN_AGENT_ENDPOINT)."
            } else {
                "Execution profile uses ci-webhook mode but ciTriggerUrl is not configured."
            },
        )
    } else {
        // The headers of a profile are for its CI address only.
        match headers((!agent).then_some(&profile.ci_headers)) {
            Some(headers) => post(state, target, url, headers, &payload).await,
            None => Outcome::new("failed", "CI headers of the execution profile are invalid"),
        }
    };
    outcome.command = Some(command);
    Ok(outcome)
}

/// `None` when a name or a value cannot be a header. The reason is not reported,
/// because it would repeat the secret.
fn headers(configured: Option<&Map<String, Value>>) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    // GitHub, among others, refuses a request without it.
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static("veriqorn-server"),
    );
    for (name, value) in configured.into_iter().flatten() {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let mut value = HeaderValue::from_str(value.as_str()?).ok()?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Some(headers)
}

async fn post(
    state: &ServerState,
    target: &str,
    url: &str,
    headers: HeaderMap,
    payload: &Value,
) -> Outcome {
    let response = match state
        .config
        .outbound
        .open(url, headers, payload, &state.config.trust, SEND_TIMEOUT)
        .await
    {
        Ok(response) => response,
        Err(error) => return Outcome::new("failed", error.message),
    };
    let status = response.status();
    if !status.is_success() {
        return Outcome::new(
            "failed",
            format!("{target} returned HTTP {}", status.as_u16()),
        );
    }
    // The request is accepted; the run id in the answer is optional.
    let body = Limited::new(response.into_body(), ANSWER_LIMIT).collect();
    let external_run_id = tokio::time::timeout(SEND_TIMEOUT, body)
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|body| serde_json::from_slice::<Value>(&body.to_bytes()).ok())
        .and_then(|body| body["externalRunId"].as_str().map(str::to_owned));
    Outcome {
        status: "running",
        message: None,
        command: None,
        external_run_id,
    }
}

/// Stores the outcome. A cancellation or a CI callback may have changed the job
/// while the request was on its way; their status wins.
async fn record(state: &ServerState, job_id: &str, outcome: Outcome) -> Result<(), HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let Some(row) = transaction
        .query_opt(
            r#"
        SELECT status, metadata FROM public.test_rerun_job
        WHERE id = $1::text::uuid AND "dispatchState" = 'sending' FOR UPDATE
    "#,
            &[&job_id],
        )
        .await?
    else {
        return Ok(());
    };
    let queued = row.get::<_, &str>(0) == "queued";
    let mut metadata = match row.get::<_, Option<Value>>(1) {
        Some(Value::Object(metadata)) => metadata,
        _ => Map::new(),
    };
    let mut execution = json!({"accepted": outcome.status == "running"});
    if let Some(command) = &outcome.command {
        execution["renderedCommand"] = json!(command);
    }
    if let Some(id) = &outcome.external_run_id {
        execution["externalRunId"] = json!(id);
    }
    metadata.insert("execution".to_owned(), execution);
    transaction
        .execute(
            r#"
        UPDATE public.test_rerun_job SET
            "dispatchState" = NULL, "dispatchClaimedAt" = NULL, metadata = $2,
            status = CASE WHEN status = 'queued' THEN $3::text ELSE status END,
            message = CASE WHEN status = 'queued' THEN COALESCE($4::text, message) ELSE message END,
            "startedAt" = CASE WHEN status = 'queued' AND $3::text = 'running'
                THEN now() ELSE "startedAt" END,
            "completedAt" = CASE WHEN status = 'queued' AND $3::text = 'failed'
                THEN now() ELSE "completedAt" END,
            "updatedAt" = now()
        WHERE id = $1::text::uuid
    "#,
            &[
                &job_id,
                &Value::Object(metadata),
                &outcome.status,
                &outcome.message,
            ],
        )
        .await?;
    if queued && outcome.status == "failed" {
        finish_items(&transaction, job_id, "failed", outcome.message.as_deref()).await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// Gives the open items of a job its final status.
async fn finish_items(
    transaction: &Transaction<'_>,
    job_id: &str,
    status: &str,
    message: Option<&str>,
) -> Result<(), HttpError> {
    transaction
        .execute(
            r#"
        UPDATE public.test_rerun_job_item
        SET status = $2, message = COALESCE(NULLIF($3, ''), message), "updatedAt" = now()
        WHERE "rerunJobId" = $1::text::uuid AND status IN ('queued', 'running')
    "#,
            &[&job_id, &status, &message],
        )
        .await?;
    Ok(())
}

/// Sends the jobs that nobody sends, for as long as the server runs.
pub async fn worker(state: ServerState) {
    let mut period = tokio::time::interval(WORKER_PERIOD);
    period.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        period.tick().await;
        if let Err(error) = sweep(&state).await {
            eprintln!("Unable to process pending reruns: {error}");
        }
    }
}

/// One round of the [`worker`].
async fn sweep(state: &ServerState) -> Result<(), HttpError> {
    let pending: Vec<String> = {
        let db = state.db().await?;
        // Jobs that will never be sent: an interrupted sending, or a project
        // that was archived before it.
        let interrupted = format!(
            r#"
            WITH given_up AS (
                UPDATE public.test_rerun_job SET
                    "dispatchState" = NULL, "dispatchClaimedAt" = NULL,
                    status = CASE WHEN status = 'queued' THEN 'failed' ELSE status END,
                    message = CASE WHEN status = 'queued' THEN $1 ELSE message END,
                    "completedAt" = CASE WHEN status = 'queued' THEN now() ELSE "completedAt" END,
                    "updatedAt" = now()
                WHERE "dispatchState" = 'sending'
                    AND "dispatchClaimedAt" < now() - interval '{CLAIM_LIFETIME}'
                RETURNING id, status
            )
            UPDATE public.test_rerun_job_item AS item
            SET status = 'failed', message = $1, "updatedAt" = now()
            FROM given_up
            WHERE item."rerunJobId" = given_up.id AND given_up.status = 'failed'
                AND item.status IN ('queued', 'running')
        "#
        );
        db.execute(&interrupted, &[&INTERRUPTED]).await?;
        db.execute(
            r#"
            WITH given_up AS (
                UPDATE public.test_rerun_job AS job SET
                    "dispatchState" = NULL, status = 'failed', message = $1,
                    "completedAt" = now(), "updatedAt" = now()
                FROM public.project AS project
                WHERE job."dispatchState" = 'pending' AND job.status = 'queued'
                    AND project.id = job."projectId" AND project."isArchived"
                RETURNING job.id
            )
            UPDATE public.test_rerun_job_item AS item
            SET status = 'failed', message = $1, "updatedAt" = now()
            FROM given_up
            WHERE item."rerunJobId" = given_up.id AND item.status IN ('queued', 'running')
        "#,
            &[&ARCHIVED],
        )
        .await?;
        let due = format!(
            r#"
            SELECT id::text FROM public.test_rerun_job
            WHERE "dispatchState" = 'pending' AND status = 'queued'
                AND "createdAt" < now() - interval '{PENDING_GRACE}'
            ORDER BY "createdAt" LIMIT 20
        "#
        );
        let rows = db.query(&due, &[]).await?;
        rows.iter().map(|row| row.get(0)).collect()
    };
    for job_id in pending {
        dispatch(state, &job_id).await?;
    }
    Ok(())
}

/// The id of a job in the form of the database. Any other text names no job.
fn job_key(job_id: &str) -> Result<String, HttpError> {
    Uuid::parse_str(job_id)
        .map(|id| id.to_string())
        .map_err(|_| job_not_found())
}

async fn load_job(
    db: &impl GenericClient,
    project_id: &str,
    job_id: &str,
) -> Result<Value, HttpError> {
    let mut job: Value = db
        .query_opt(
            r#"
        SELECT json_build_object(
            'jobId', id, 'parentRunId', "parentRunId", 'childRunId', "childRunId",
            'projectId', "projectId", 'status', status, 'framework', framework,
            'executionMode', "executionMode", 'selectionMode', "selectionMode",
            'selectors', selectors, 'createdAt', "createdAt", 'updatedAt', "updatedAt",
            'startedAt', "startedAt", 'completedAt', "completedAt",
            'message', NULLIF(message, ''))
        FROM public.test_rerun_job WHERE id = $1::text::uuid AND "projectId" = $2
    "#,
            &[&job_id, &project_id],
        )
        .await?
        .ok_or_else(job_not_found)?
        .get(0);
    if let Some(fields) = job.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    Ok(timestamps::publish(
        job,
        &["createdAt", "updatedAt", "startedAt", "completedAt"],
    ))
}

async fn read(
    State(state): State<ServerState>,
    access: ProjectViewer,
    Path((_, job_id)): Path<(String, String)>,
) -> Result<Reply, HttpError> {
    let job_id = job_key(&job_id)?;
    let db = state.db().await?;
    Ok(ok(load_job(&**db, &access.project_id, &job_id).await?))
}

/// The status and the metadata of a job, which stays locked until the commit.
async fn lock_job(
    transaction: &Transaction<'_>,
    project_id: &str,
    job_id: &str,
) -> Result<(String, Option<Value>), HttpError> {
    let row = transaction
        .query_opt(
            r#"
        SELECT status, metadata FROM public.test_rerun_job
        WHERE id = $1::text::uuid AND "projectId" = $2 FOR UPDATE
    "#,
            &[&job_id, &project_id],
        )
        .await?
        .ok_or_else(job_not_found)?;
    Ok((row.get(0), row.get(1)))
}

async fn cancel(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    Path((_, job_id)): Path<(String, String)>,
) -> Result<Reply, HttpError> {
    let job_id = job_key(&job_id)?;
    let project_id = &access.project_id;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project_id, role).await?;
    let (status, _) = lock_job(&transaction, project_id, &job_id).await?;
    match status.as_str() {
        "canceled" => {}
        "completed" | "failed" => {
            return Err(HttpError::bad_request(
                "RERUN_INVALID_STATE",
                format!("Cannot cancel rerun job in status '{status}'"),
            ));
        }
        _ => {
            let message = format!("Canceled by {}", access.user.id);
            // A claimed job stays claimed: its sending records the outcome.
            transaction
                .execute(
                    r#"
                UPDATE public.test_rerun_job
                SET status = 'canceled', message = $2, "completedAt" = now(), "updatedAt" = now(),
                    "dispatchState" = NULLIF("dispatchState", 'pending')
                WHERE id = $1::text::uuid
            "#,
                    &[&job_id, &message],
                )
                .await?;
            finish_items(&transaction, &job_id, "canceled", Some(&message)).await?;
        }
    }
    let job = load_job(&*transaction, project_id, &job_id).await?;
    transaction.commit().await?;
    Ok(ok(job))
}

/// `childRunId` of a status report. Like Bun, another type counts as absent.
fn child_run(body: &Value) -> Result<Option<i32>, HttpError> {
    let Value::Number(number) = &body["childRunId"] else {
        return Ok(None);
    };
    number
        .as_i64()
        .and_then(|id| i32::try_from(id).ok())
        .filter(|id| *id > 0)
        .map(Some)
        .ok_or_else(|| invalid("childRunId must name a run of this project"))
}

async fn update_status(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    Path((_, job_id)): Path<(String, String)>,
    request: Request,
) -> Result<Reply, HttpError> {
    let body = JsonBody::optional(request, &state)
        .await?
        .unwrap_or_else(|| json!({}));
    let status = body["status"]
        .as_str()
        .filter(|status| STATUSES.contains(status))
        .ok_or_else(|| invalid("status is required and must be a valid rerun status"))?;
    let message = body["message"].as_str();
    if message.is_some_and(|message| message.contains('\0')) {
        return Err(invalid("message must not contain a null character"));
    }
    let child_run_id = child_run(&body)?;
    let job_id = job_key(&job_id)?;
    let project_id = &access.project_id;

    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project_id, role).await?;
    let (current, metadata) = lock_job(&transaction, project_id, &job_id).await?;
    let allowed = match current.as_str() {
        "queued" => matches!(status, "canceled" | "failed" | "running"),
        "running" => matches!(status, "canceled" | "completed" | "failed"),
        _ => false,
    };
    if current != status && !allowed {
        return Err(HttpError::bad_request(
            "RERUN_INVALID_TRANSITION",
            format!("Invalid rerun job transition '{current}' -> '{status}'"),
        ));
    }
    if let Some(run_id) = child_run_id {
        transaction
            .query_opt(
                r#"
            SELECT 1 FROM public.test_run
            WHERE id = $1 AND ("projectId" = $2 OR ($2 = 'default' AND "projectId" IS NULL))
        "#,
                &[&run_id, project_id],
            )
            .await?
            .ok_or_else(|| invalid("childRunId must name a run of this project"))?;
    }
    let metadata = body["meta"].as_object().map(|meta| {
        let mut merged = match metadata {
            Some(Value::Object(metadata)) => metadata,
            _ => Map::new(),
        };
        merged.extend(meta.clone());
        Value::Object(merged)
    });
    let terminal = matches!(status, "canceled" | "completed" | "failed");
    // A repeated report keeps the time at which the job ended.
    transaction
        .execute(
            r#"
        UPDATE public.test_rerun_job SET
            status = $2::text,
            message = COALESCE($3, message),
            "childRunId" = COALESCE($4, "childRunId"),
            metadata = COALESCE($5, metadata),
            "startedAt" = CASE WHEN $2::text = 'running'
                THEN COALESCE("startedAt", now()) ELSE "startedAt" END,
            "completedAt" = CASE WHEN $6 THEN COALESCE("completedAt", now())
                ELSE "completedAt" END,
            "dispatchState" = CASE WHEN $2::text = 'queued' THEN "dispatchState"
                ELSE NULLIF("dispatchState", 'pending') END,
            "updatedAt" = now()
        WHERE id = $1::text::uuid
    "#,
            &[
                &job_id,
                &status,
                &message,
                &child_run_id,
                &metadata,
                &terminal,
            ],
        )
        .await?;
    if terminal {
        finish_items(&transaction, &job_id, status, message).await?;
    }
    let job = load_job(&*transaction, project_id, &job_id).await?;
    transaction.commit().await?;
    Ok(ok(job))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    const SECRET: &str = "Synthetic-Ci-Token";

    /// A CI server and agent on the loopback. It keeps every request and answers
    /// by the path: `/hang` never, `/refuse` with 500, others with 202.
    struct Ci {
        origin: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Ci {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = requests.clone();
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(answer(stream, log.clone()));
                }
            });
            Self { origin, requests }
        }

        async fn server(&self) -> TestServer {
            let agent = format!("{}/agent", self.origin);
            TestServer::start_with(&[
                ("OUTBOUND_ALLOWED_HOSTS", "127.0.0.1"),
                ("OUTBOUND_PRIVATE_ALLOWED_ORIGINS", &self.origin),
                ("TEST_RERUN_AGENT_ENDPOINT", &agent),
            ])
            .await
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }

        /// The headers and the JSON body of one request.
        fn request(&self, index: usize) -> (String, Value) {
            let request = self.requests()[index].clone();
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            (head.to_owned(), serde_json::from_str(body).unwrap())
        }
    }

    async fn answer(mut stream: TcpStream, log: Arc<Mutex<Vec<String>>>) {
        let mut request = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = stream.read(&mut chunk).await.unwrap();
            if read == 0 {
                return;
            }
            request.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&request);
            let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                head.lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .is_some_and(|length| body.len() >= length.parse().unwrap())
            });
            if complete {
                break;
            }
        }
        let request = String::from_utf8(request).unwrap();
        let path = request.split(' ').nth(1).unwrap().to_owned();
        log.lock().unwrap().push(request);
        if path == "/hang" {
            std::future::pending::<()>().await;
        }
        let status = if path == "/refuse" {
            "500 No"
        } else {
            "202 Accepted"
        };
        let body = json!({"externalRunId": "ci-7", "echo": SECRET}).to_string();
        let answer = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(answer.as_bytes()).await.unwrap();
    }

    fn profile(url: &str) -> Value {
        json!({
            "id": "ci", "name": "CI", "framework": "playwright", "executionMode": "ci-webhook",
            "commandTemplate": "npx playwright test --grep \"{{selectorExpression}}\"",
            "ciTriggerUrl": url, "ciHeaders": {"Authorization": format!("Bearer {SECRET}")},
        })
    }

    struct Fixture {
        admin: String,
        project: String,
        path: String,
        run: i32,
        rerun: String,
    }

    impl Fixture {
        async fn new(server: &TestServer) -> Self {
            let admin = server.admin().await;
            let project = server
                .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
                .await["id"]
                .as_str()
                .unwrap()
                .to_owned();
            let path = format!("/api/v1/projects/{project}");
            let run: i32 = server
                .database
                .db()
                .await
                .query_one(
                    r#"INSERT INTO public.test_run (name, "projectId") VALUES ('run', $1) RETURNING id"#,
                    &[&project],
                )
                .await
                .unwrap()
                .get(0);
            let rerun = format!("{path}/runs/{run}/rerun");
            Self {
                admin,
                project,
                path,
                run,
                rerun,
            }
        }

        async fn profiles(&self, server: &TestServer, profiles: Value) {
            let path = format!(
                "/api/v1/settings/testRerunProfiles?projectId={}",
                self.project
            );
            let body = json!({"value": {"profiles": profiles}});
            server.data("POST", &path, &self.admin, body).await;
        }

        async fn start(&self, server: &TestServer) -> Value {
            let body = json!({"selectors": [{"value": "logs in"}]});
            server.data("POST", &self.rerun, &self.admin, body).await
        }

        fn job(&self, job: &Value) -> String {
            format!("{}/reruns/{}", self.path, job["jobId"].as_str().unwrap())
        }
    }

    async fn scalar(server: &TestServer, query: &str) -> String {
        let db = server.database.db().await;
        db.query_one(query, &[]).await.unwrap().get(0)
    }

    async fn run_sql(server: &TestServer, statement: &str) {
        let db = server.database.db().await;
        db.batch_execute(statement).await.unwrap();
    }

    const ITEMS: &str = "SELECT string_agg(status, ',') FROM public.test_rerun_job_item";

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_rerun_is_sent_to_ci_and_followed_to_its_end() {
        let ci = Ci::start().await;
        let server = ci.server().await;
        let shop = Fixture::new(&server).await;
        let admin = &shop.admin;
        let (id, viewer) = server.user(admin, "viewer@example.test").await;
        let member = json!({"userId": id, "projectRole": "viewer"});
        server
            .data("POST", &format!("{}/members", shop.path), admin, member)
            .await;
        shop.profiles(&server, json!([profile(&format!("{}/ci", ci.origin))]))
            .await;

        let body = json!({"selectors": [
            {"kind": "testName", "value": " logs in \"$&\" "},
            {"kind": "allureId", "value": 17, "testResultId": Uuid::nil().to_string()},
            {"kind": "nonsense", "value": "dropped"},
            null,
        ], "triggerMode": "full_pipeline", "metadata": {"source": "test"}});
        let refused = server
            .refusal("POST", &shop.rerun, &viewer, body.clone())
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let job = server.data("POST", &shop.rerun, admin, body).await;
        assert_eq!(job["status"], "running", "{job}");
        assert_eq!(job["selectionMode"], "selected");
        assert_eq!(job["parentRunId"], shop.run);
        assert!(job["startedAt"].as_str().unwrap().ends_with('Z'));
        assert!(job.get("message").is_none() && job.get("completedAt").is_none());
        assert!(!job.to_string().contains(SECRET), "{job}");

        assert_eq!(ci.requests().len(), 1);
        let (head, sent) = ci.request(0);
        assert!(head.starts_with("POST /ci "), "{head}");
        assert!(head.contains(&format!("authorization: Bearer {SECRET}")));
        assert!(head.contains("user-agent: veriqorn-server"));
        assert_eq!(sent["triggerMode"], "full_pipeline");
        assert_eq!(
            sent["command"],
            r#"npx playwright test --grep "(?:logs in \x22\x24\x26\x22|17)""#
        );
        assert_eq!(sent["commandArgs"][0], "--grep");
        assert_eq!(sent["selectors"].as_array().unwrap().len(), 2);
        let metadata = "SELECT metadata::text FROM public.test_rerun_job";
        let metadata = scalar(&server, metadata).await;
        assert!(
            metadata.contains("ci-7") && metadata.contains("source"),
            "{metadata}"
        );
        assert!(!metadata.contains(SECRET), "{metadata}");

        let path = shop.job(&job);
        let seen = server.data("GET", &path, &viewer, Value::Null).await;
        assert_eq!(seen, job);
        let status = format!("{path}/status");
        for (body, expected) in [
            (json!({"status": "done"}), "400 RERUN_VALIDATION"),
            (json!({"status": "queued"}), "400 RERUN_INVALID_TRANSITION"),
            (
                json!({"status": "completed", "childRunId": 99_999}),
                "400 RERUN_VALIDATION",
            ),
        ] {
            assert_eq!(server.refusal("POST", &status, admin, body).await, expected);
        }
        let report = json!({"status": "completed", "childRunId": shop.run, "message": "green"});
        let done = server.data("POST", &status, admin, report.clone()).await;
        assert_eq!(done["status"], "completed");
        assert_eq!(done["childRunId"], shop.run);
        let again = server.data("POST", &status, admin, report).await;
        assert_eq!(again["completedAt"], done["completedAt"]);
        assert_eq!(scalar(&server, ITEMS).await, "completed,completed");
        let cancel_path = format!("{path}/cancel");
        let refused = server
            .refusal("POST", &cancel_path, admin, Value::Null)
            .await;
        assert_eq!(refused, "400 RERUN_INVALID_STATE");

        for path in [
            format!("{}/reruns/{}", shop.path, Uuid::nil()),
            format!("{}/reruns/x", shop.path),
            format!(
                "/api/v1/projects/default/reruns/{}",
                job["jobId"].as_str().unwrap()
            ),
        ] {
            let refused = server.refusal("GET", &path, admin, Value::Null).await;
            assert_eq!(refused, "404 RERUN_NOT_FOUND");
        }
        for (run, body, expected) in [
            (
                "1x",
                json!({"selectors": [{"value": "a"}]}),
                "400 RERUN_VALIDATION",
            ),
            (
                "99999",
                json!({"selectors": [{"value": "a"}]}),
                "404 RERUN_PARENT_NOT_FOUND",
            ),
            ("1", json!({}), "400 RERUN_VALIDATION"),
            (
                "1",
                json!({"selectors": [{"value": "a\nrm"}]}),
                "400 RERUN_VALIDATION",
            ),
            (
                "1",
                json!({"selectors": [{"value": "a"}], "executionProfileId": "gone"}),
                "400 RERUN_PROFILE_NOT_FOUND",
            ),
        ] {
            let path = format!("{}/runs/{run}/rerun", shop.path);
            assert_eq!(server.refusal("POST", &path, admin, body).await, expected);
        }
        // A second shell would read the name as a command.
        let mut nested = profile(&format!("{}/ci", ci.origin));
        nested["commandTemplate"] =
            json!("sh -c \"npx playwright test --grep '{{selectorExpression}}'\"");
        shop.profiles(&server, json!([nested])).await;
        let body = json!({"selectors": [{"value": "a'; id; '"}]});
        let refused = server.refusal("POST", &shop.rerun, admin, body).await;
        assert_eq!(refused, "400 RERUN_UNSAFE_COMMAND");
        let count = "SELECT count(*)::text FROM public.test_rerun_job";
        assert_eq!(scalar(&server, count).await, "1");
        assert_eq!(ci.requests().len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn refused_and_unconfigured_requests_are_reported_without_secrets() {
        let ci = Ci::start().await;
        let server = ci.server().await;
        let shop = Fixture::new(&server).await;

        // Without profiles the job waits for a status report.
        let job = shop.start(&server).await;
        assert_eq!(job["status"], "queued");
        assert_eq!(job["executionMode"], "ci-webhook");
        let cancel_path = format!("{}/cancel", shop.job(&job));
        let canceled = server
            .data("POST", &cancel_path, &shop.admin, Value::Null)
            .await;
        assert_eq!(canceled["status"], "canceled");
        assert!(
            canceled["message"]
                .as_str()
                .unwrap()
                .starts_with("Canceled by ")
        );
        let again = server
            .data("POST", &cancel_path, &shop.admin, Value::Null)
            .await;
        assert_eq!(again, canceled);
        run_sql(&server, "DELETE FROM public.test_rerun_job").await;

        for (url, headers, status, message) in [
            (
                format!("{}/refuse", ci.origin),
                json!({}),
                "failed",
                "CI webhook returned HTTP 500",
            ),
            (
                "http://localhost:9/ci".to_owned(),
                json!({}),
                "failed",
                "Outbound host is not allowlisted",
            ),
            (
                format!("{}/ci", ci.origin),
                json!({"x-token": format!("{SECRET}\n")}),
                "failed",
                "CI headers of the execution profile are invalid",
            ),
            (
                String::new(),
                json!({}),
                "queued",
                "Execution profile uses ci-webhook mode but ciTriggerUrl is not configured.",
            ),
        ] {
            let mut entry = profile(&url);
            entry["ciHeaders"] = headers;
            shop.profiles(&server, json!([entry])).await;
            let job = shop.start(&server).await;
            assert_eq!(job["status"], status, "{job}");
            assert_eq!(job["message"], message);
            assert!(!job.to_string().contains(SECRET), "{job}");
            let items = if status == "failed" {
                "failed"
            } else {
                "queued"
            };
            assert_eq!(scalar(&server, ITEMS).await, items);
            run_sql(&server, "DELETE FROM public.test_rerun_job").await;
        }

        let mut entry = profile("");
        entry["executionMode"] = json!("agent");
        shop.profiles(&server, json!([entry])).await;
        let job = shop.start(&server).await;
        assert_eq!(job["status"], "running", "{job}");
        let (head, sent) = ci.request(ci.requests().len() - 1);
        assert!(head.starts_with("POST /agent "), "{head}");
        assert_eq!(sent["args"][0], "--grep");
        assert!(
            !head.contains(SECRET),
            "CI headers must not reach the agent"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_restart_neither_loses_a_job_nor_sends_it_twice() {
        let ci = Ci::start().await;
        let server = ci.server().await;
        let shop = Fixture::new(&server).await;
        shop.profiles(&server, json!([profile(&format!("{}/ci", ci.origin))]))
            .await;
        // What a server leaves that stops after the commit and before the claim.
        let insert = format!(
            r#"
            INSERT INTO public.test_rerun_job ("parentRunId", "projectId", "requestedByUserId",
                framework, "executionMode", "selectionMode", "executionProfileId", selectors,
                "dispatchState")
            VALUES ({}, '{}', '1', 'playwright', 'ci-webhook', 'single', 'ci',
                '[{{"kind": "testName", "value": "logs in"}}]', 'pending')
        "#,
            shop.run, shop.project
        );
        run_sql(&server, &insert).await;
        let state = "SELECT concat(status, ' ', \"dispatchState\") FROM public.test_rerun_job";
        sweep(&server.state).await.unwrap();
        assert_eq!(scalar(&server, state).await, "queued pending");
        assert!(ci.requests().is_empty(), "a new job belongs to its request");

        let age = r#"UPDATE public.test_rerun_job SET "createdAt" = now() - interval '1 hour'"#;
        run_sql(&server, age).await;
        let (first, second) = tokio::join!(sweep(&server.state), sweep(&server.state));
        first.unwrap();
        second.unwrap();
        sweep(&server.state).await.unwrap();
        assert_eq!(scalar(&server, state).await, "running ");
        assert_eq!(ci.requests().len(), 1);

        // A server that stops while it sends.
        run_sql(&server, "DELETE FROM public.test_rerun_job").await;
        shop.profiles(&server, json!([profile(&format!("{}/hang", ci.origin))]))
            .await;
        run_sql(&server, &insert).await;
        run_sql(&server, age).await;
        let sending = {
            let state = server.state.clone();
            tokio::spawn(async move { sweep(&state).await })
        };
        while ci.requests().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sending.abort();
        assert!(sending.await.unwrap_err().is_cancelled());
        sweep(&server.state).await.unwrap();
        assert_eq!(scalar(&server, state).await, "queued sending");

        run_sql(
            &server,
            r#"UPDATE public.test_rerun_job SET "dispatchClaimedAt" = now() - interval '1 hour'"#,
        )
        .await;
        sweep(&server.state).await.unwrap();
        sweep(&server.state).await.unwrap();
        assert_eq!(scalar(&server, state).await, "failed ");
        let message = "SELECT message FROM public.test_rerun_job";
        assert_eq!(scalar(&server, message).await, INTERRUPTED);
        assert_eq!(ci.requests().len(), 2);

        // A canceled job and a job of an archived project are not sent.
        run_sql(&server, "DELETE FROM public.test_rerun_job").await;
        run_sql(&server, &insert).await;
        run_sql(&server, age).await;
        run_sql(
            &server,
            "UPDATE public.project SET \"isArchived\" = true WHERE id <> 'default'",
        )
        .await;
        sweep(&server.state).await.unwrap();
        assert_eq!(scalar(&server, state).await, "failed ");
        assert_eq!(scalar(&server, message).await, ARCHIVED);
        assert_eq!(ci.requests().len(), 2);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_late_answer_keeps_a_cancellation_and_a_withdrawn_role_stops_a_rerun() {
        let ci = Ci::start().await;
        let server = ci.server().await;
        let shop = Fixture::new(&server).await;
        let admin = &shop.admin;
        let (id, user) = server.user(admin, "user@example.test").await;
        let member = json!({"userId": id, "projectRole": "maintainer"});
        server
            .data("POST", &format!("{}/members", shop.path), admin, member)
            .await;

        let job = shop.start(&server).await;
        let claimed = r#"UPDATE public.test_rerun_job
            SET "dispatchState" = 'sending', "dispatchClaimedAt" = now()"#;
        run_sql(&server, claimed).await;
        let cancel_path = format!("{}/cancel", shop.job(&job));
        server.data("POST", &cancel_path, &user, Value::Null).await;
        let outcome = Outcome::new("failed", "late");
        record(&server.state, job["jobId"].as_str().unwrap(), outcome)
            .await
            .unwrap();
        let after = server
            .data("GET", &shop.job(&job), &user, Value::Null)
            .await;
        assert_eq!(after["status"], "canceled");
        assert_ne!(after["message"], "late");
        assert_eq!(scalar(&server, ITEMS).await, "canceled");
        run_sql(&server, "DELETE FROM public.test_rerun_job").await;

        shop.profiles(&server, json!([profile(&format!("{}/ci", ci.origin))]))
            .await;
        let withdraw = format!(r#"DELETE FROM public.project_membership WHERE "userId" = {id}"#);
        let body = json!({"selectors": [{"value": "logs in"}]});
        let refused = server
            .refusal_after(&withdraw, "POST", &shop.rerun, &user, body)
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let count = "SELECT count(*)::text FROM public.test_rerun_job";
        assert_eq!(scalar(&server, count).await, "0");
        assert!(ci.requests().is_empty());
    }

    #[test]
    fn profiles_follow_the_stored_setting() {
        let raw = json!({"activeProfileId": "two", "profiles": [
            {"id": "one", "name": "A", "commandTemplate": "x", "framework": "junit"},
            {"id": "two", "name": "B", "commandTemplate": "x", "framework": "junit",
                "enabled": false},
            {"id": "", "name": "no id", "commandTemplate": "x"},
        ]});
        let profiles = Profiles::parse(&raw.to_string());
        assert_eq!(profiles.list.len(), 2);
        let code = |result: Result<Option<&Profile>, HttpError>| result.err().unwrap().code;
        assert_eq!(code(profiles.resolve(None, None)), "RERUN_PROFILE_DISABLED");
        let named = profiles.resolve(Some("one"), None).unwrap().unwrap();
        assert_eq!(
            (named.framework, named.trigger_mode),
            ("junit", "tests_only")
        );
        assert!(Profiles::parse("{").resolve(None, None).unwrap().is_none());
        let mixed = json!({"profiles": [
            {"id": "one", "name": "A", "commandTemplate": "x", "framework": "junit"},
            {"id": "two", "name": "B", "commandTemplate": "x"},
        ]});
        let mixed = Profiles::parse(&mixed.to_string());
        assert_eq!(code(mixed.resolve(None, None)), "RERUN_MULTIPLE_FRAMEWORKS");
    }
}
