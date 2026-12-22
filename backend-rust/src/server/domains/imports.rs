//! Import of Allure reports into test runs.
//!
//! The request ends when the import has ended, so its answer is the result. The
//! import itself goes on when the client leaves. See [`pipeline`] for what
//! happens when the server stops in the middle.

mod allure;
mod directory;
mod form;
mod identity;
mod marks;
mod pipeline;
mod report;
mod slots;
mod spool;
#[cfg(test)]
mod tests;
mod zip;

pub use marks::forget_interrupted;
pub use pipeline::{ImportLimits, watch};

use super::runs;
use crate::server::{
    auth::{
        CurrentUser, ProjectMaintainer,
        project::{self, DEFAULT_PROJECT_ID, ProjectRole},
    },
    error::HttpError,
    http::{JsonBody, Reply, ok},
    routes::Routes,
    state::ServerState,
    validation::{check, query},
};
use axum::{
    extract::{FromRequest, Request, State},
    http::{Method, StatusCode, Uri, header::CONTENT_TYPE},
};
use form::Form;
use pipeline::{NewRun, Target};
use report::Report;
use serde_json::{Value, json};
use slots::Slot;
use spool::Slice;
use std::{borrow::Cow, time::Duration};
use tokio::{task::spawn_blocking, time::timeout};

const JOBS: &str = "/api/v1/projects/{projectId}/imports/allure-jobs";
const VALIDATION: &str = "IMPORT_VALIDATION";
const PAYLOAD: &str = "Invalid import job payload";

/// How long an upload may take. A client that sends slowly holds a slot.
const MAX_UPLOAD_TIME: Duration = Duration::from_secs(30 * 60);

pub fn routes() -> Routes {
    let post = || Method::POST;
    Routes::default()
        .post(JOBS, jobs)
        .legacy(
            post(),
            "/api/v1/projects/{projectId}/imports/allure/path",
            JOBS,
            path_of_project,
        )
        .legacy(
            post(),
            "/api/v1/projects/{projectId}/imports/allure/files",
            JOBS,
            |state: State<ServerState>, access: ProjectMaintainer, request: Request| {
                upload_to_project(state, access, request, Kind::File)
            },
        )
        .legacy(
            post(),
            "/api/v1/projects/{projectId}/imports/allure/batch-files",
            JOBS,
            |state: State<ServerState>, access: ProjectMaintainer, request: Request| {
                upload_to_project(state, access, request, Kind::Batch)
            },
        )
        .legacy(
            post(),
            "/api/v1/projects/{projectId}/imports/allure/ci-zip",
            JOBS,
            |state: State<ServerState>, access: ProjectMaintainer, request: Request| {
                upload_to_project(state, access, request, Kind::Archive)
            },
        )
        .legacy(
            post(),
            "/upload/allure-results",
            JOBS,
            |state: State<ServerState>, user: CurrentUser, request: Request| {
                upload(state, user, request, Kind::File)
            },
        )
        .legacy(
            post(),
            "/upload/allure-results-multiple",
            JOBS,
            |state: State<ServerState>, user: CurrentUser, request: Request| {
                upload(state, user, request, Kind::Batch)
            },
        )
        .legacy(
            post(),
            "/upload/ci/allure-results",
            JOBS,
            |state: State<ServerState>, user: CurrentUser, request: Request| {
                upload(state, user, request, Kind::Archive)
            },
        )
        .legacy(post(), "/upload/allure-results-from-path", JOBS, path)
        .legacy(post(), "/allure-import/import", JOBS, path)
}

fn invalid(message: impl Into<Cow<'static, str>>) -> HttpError {
    HttpError::bad_request(VALIDATION, message)
}

fn too_large(message: impl Into<Cow<'static, str>>) -> HttpError {
    HttpError::new(StatusCode::PAYLOAD_TOO_LARGE, "IMPORT_TOO_LARGE", message)
}

fn busy(message: impl Into<Cow<'static, str>>) -> HttpError {
    HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "IMPORT_BUSY", message)
}

/// Where the files of an import come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Path,
    File,
    Batch,
    Archive,
}

impl Kind {
    const ALL: [Self; 4] = [Self::Path, Self::File, Self::Batch, Self::Archive];

    fn as_str(self) -> &'static str {
        match self {
            Self::Path => "directory_path",
            Self::File => "uploaded_file",
            Self::Batch => "uploaded_batch",
            Self::Archive => "ci_archive",
        }
    }

    fn fallback_name(self) -> &'static str {
        if self == Self::Archive {
            "CI Run"
        } else {
            "Imported Run"
        }
    }
}

/// An upload to one of the paths that say what it is.
async fn upload_to_project(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    request: Request,
    kind: Kind,
) -> Result<Reply, HttpError> {
    let slot = state.imports.slots.take(access.user.id).await?;
    let form = receive(&state, request).await?;
    let source = Source::Upload(kind, form);
    import(state, access.user, access.project_id, source, slot).await
}

/// An upload to a path without a project. The form names it, so its role is
/// checked after the body was read. Before that, the user must be someone who may
/// import at all.
async fn upload(
    State(state): State<ServerState>,
    user: CurrentUser,
    request: Request,
    kind: Kind,
) -> Result<Reply, HttpError> {
    maintains_something(&state, &user).await?;
    let slot = state.imports.slots.take(user.id).await?;
    let uri = request.uri().clone();
    let form = receive(&state, request).await?;
    let named = |name: &str| form.fields[name].as_str();
    let by_archive = named("project").filter(|_| kind == Kind::Archive);
    let project = named("projectId").or(by_archive);
    let project = writable(&state, &user, project, &uri).await?;
    import(state, user, project, Source::Upload(kind, form), slot).await
}

/// Refuses a user who may not import into any project.
async fn maintains_something(state: &ServerState, user: &CurrentUser) -> Result<(), HttpError> {
    if user.is_admin() {
        return Ok(());
    }
    let row = state
        .db()
        .await?
        .query_one(
            r#"
        SELECT bool_or(NOT project."isArchived") FROM public.project_membership AS member
        JOIN public.project AS project ON project.id = member."projectId"
        WHERE member."userId" = $1 AND member."projectRole" IN ('maintainer', 'owner')
    "#,
            &[&user.id],
        )
        .await?;
    match row.get(0) {
        Some(true) => Ok(()),
        Some(false) => Err(project::archived()),
        None => Err(project::forbidden()),
    }
}

/// The project of a request to a path without one.
async fn writable(
    state: &ServerState,
    user: &CurrentUser,
    given: Option<&str>,
    uri: &Uri,
) -> Result<String, HttpError> {
    let query = query(uri);
    let named = [given, query["projectId"].as_str()];
    let mut named = named
        .into_iter()
        .flatten()
        .filter(|id| !id.trim().is_empty());
    let project = named.next().unwrap_or(DEFAULT_PROJECT_ID);
    let grant = project::grant(state, user, project).await?;
    grant.require_active()?;
    grant.require(ProjectRole::Maintainer)?;
    Ok(grant.project_id)
}

async fn jobs(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    request: Request,
) -> Result<Reply, HttpError> {
    let content_type = request.headers().get(CONTENT_TYPE);
    let content_type = content_type.and_then(|value| value.to_str().ok());
    let is_form = content_type.is_some_and(|value| {
        value
            .to_ascii_lowercase()
            .starts_with("multipart/form-data")
    });
    let (user, project) = (access.user, access.project_id);
    if is_form {
        let slot = state.imports.slots.take(user.id).await?;
        let form = receive(&state, request).await?;
        let kind = check(&form.fields, VALIDATION, PAYLOAD, |fields| {
            fields.one_of("sourceKind", &Kind::ALL.map(Kind::as_str))
        })?;
        let kind = Kind::ALL
            .into_iter()
            .find(|known| Some(known.as_str()) == kind);
        let kind = kind.unwrap_or(match form.files.as_slice() {
            [file] if file.is_zip() => Kind::Archive,
            [_] => Kind::File,
            _ => Kind::Batch,
        });
        // As in Bun, `uploaded_file` can come with several files.
        let kind_of_files = match kind {
            Kind::Path => return Err(invalid("An upload cannot have the kind directory_path")),
            Kind::File if form.files.len() > 1 => Kind::Batch,
            kind => kind,
        };
        return import(
            state,
            user,
            project,
            Source::Upload(kind_of_files, form),
            slot,
        )
        .await;
    }
    let JsonBody(body) = JsonBody::from_request(request, &state).await?;
    let source = check(&body, VALIDATION, PAYLOAD, |fields| {
        let source = fields.object("source").cloned().map(Value::Object);
        // An absent source has no kind, which is what the answer then says.
        let source = source.unwrap_or_else(|| json!({}));
        let source = check(&source, VALIDATION, PAYLOAD, |source| {
            let options = Kind::ALL.map(Kind::as_str);
            let kind = source.required_one_of("kind", &options);
            let is_path = kind == Kind::Path.as_str();
            let path = source.text("directoryPath").trim().min(1).storable();
            is_path.then(|| path.required())
        });
        fields.nested("source", source).flatten()
    })?;
    let Some(directory) = source else {
        return Err(invalid(
            "JSON import requests currently support only directory_path sources",
        ));
    };
    let source = Source::Path {
        directory,
        run: body.get("run").cloned().unwrap_or_else(|| json!({})),
    };
    let slot = state.imports.slots.take(user.id).await?;
    import(state, user, project, source, slot).await
}

async fn path_of_project(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let source = flat(body)?;
    let slot = state.imports.slots.take(access.user.id).await?;
    import(state, access.user, access.project_id, source, slot).await
}

async fn path(
    State(state): State<ServerState>,
    user: CurrentUser,
    uri: Uri,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let given = body["projectId"].as_str();
    let project = writable(&state, &user, given, &uri).await?;
    let source = flat(body)?;
    let slot = state.imports.slots.take(user.id).await?;
    import(state, user, project, source, slot).await
}

/// The body of an old path: the directory is next to the fields of the run.
fn flat(mut body: Value) -> Result<Source, HttpError> {
    if let Some(fields) = body.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
        if let Some(tags) = fields.get("tags").and_then(Value::as_str) {
            let tags = tags_of(tags);
            fields.insert("tags".into(), json!(tags));
        }
    }
    let directory = check(&body, VALIDATION, PAYLOAD, |fields| {
        let path = fields.text("directoryPath").trim().min(1).storable();
        path.required()
    })?;
    let run = body;
    Ok(Source::Path { directory, run })
}

/// Tags in a form: a JSON array, or names with commas between them.
fn tags_of(text: &str) -> Vec<String> {
    let tags = match serde_json::from_str(text) {
        Ok(Value::Array(tags)) => {
            let tags = tags.into_iter().filter_map(|tag| match tag {
                Value::String(tag) => Some(tag),
                _ => None,
            });
            tags.collect()
        }
        _ => text.split(',').map(str::to_owned).collect::<Vec<_>>(),
    };
    let tags = tags.iter().map(|tag| tag.trim());
    tags.filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

async fn receive(state: &ServerState, request: Request) -> Result<Form, HttpError> {
    let (parts, body) = request.into_parts();
    let content_type = parts.headers.get(CONTENT_TYPE);
    let boundary = content_type
        .and_then(|value| form::boundary(value.to_str().ok()?))
        .ok_or_else(form::unreadable)?;
    let receiving = spool::receive(&state.config.temp_dir, &parts.headers, body);
    let body: Slice = timeout(MAX_UPLOAD_TIME, receiving).await.map_err(|_| {
        HttpError::new(
            StatusCode::REQUEST_TIMEOUT,
            "IMPORT_TIMEOUT",
            "The upload takes too long",
        )
    })??;
    blocking(move || form::parse(&body, &boundary)).await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, HttpError> + Send + 'static,
) -> Result<T, HttpError> {
    spawn_blocking(work).await.map_err(HttpError::internal)?
}

enum Source {
    Upload(Kind, Form),
    Path { directory: String, run: Value },
}

impl Source {
    fn kind(&self) -> Kind {
        match self {
            Self::Upload(kind, _) => *kind,
            Self::Path { .. } => Kind::Path,
        }
    }

    /// The fields of the run as JSON. The forms have only texts.
    fn run(&self) -> Value {
        let mut run = match self {
            Self::Upload(_, form) => form.fields.clone(),
            Self::Path { run, .. } => run.clone(),
        };
        if matches!(self, Self::Upload(..))
            && let Some(tags) = run["tags"].as_str()
        {
            run["tags"] = json!(tags_of(tags));
        }
        run
    }

    /// It blocks.
    fn open(self, state: &ServerState) -> Result<Report, HttpError> {
        match self {
            Self::Upload(Kind::Archive, form) => match form.files.as_slice() {
                [file] if file.is_zip() => Report::archive(&file.content),
                _ => Err(invalid(
                    "Uploaded file must be a ZIP file containing Allure results",
                )),
            },
            Self::Upload(_, form) if form.files.is_empty() => Err(invalid("No files uploaded")),
            Self::Upload(Kind::File, form) if form.files.len() > 1 => {
                Err(invalid("The request must have exactly one file"))
            }
            Self::Upload(_, form) => Report::uploaded(form.files),
            Self::Path { directory, .. } => {
                let root = state.config.import_root.as_ref();
                let root = root.ok_or_else(directory::off)?;
                Report::directory(directory::list(root, &directory, report::MAX_FILES)?)
            }
        }
    }
}

struct RunFields {
    name: Option<String>,
    project: Option<String>,
    branch: Option<String>,
    commit: Option<String>,
    environment: Option<String>,
    tags: Vec<String>,
    /// The run whose results are replaced.
    parent: Option<String>,
    /// The run that gets the results.
    run: Option<String>,
}

impl RunFields {
    fn check(run: &Value) -> Result<Self, HttpError> {
        let mut run = run.clone();
        // An id can be a number, as the API returns it.
        for name in ["parentRunId", "testRunId"] {
            if let Some(id) = run.get(name).and_then(Value::as_u64) {
                run[name] = json!(id.to_string());
            }
        }
        check(&run, VALIDATION, PAYLOAD, |fields| {
            let mut text = |name| {
                let text = fields.text(name).trim().storable().optional();
                text.filter(|text| !text.is_empty())
            };
            let (project, branch) = (text("project"), text("branch"));
            let (commit, environment) = (text("commit"), text("environment"));
            let mut text = |name| fields.text(name).trim().min(1).storable().optional();
            Self {
                name: text("runName"),
                parent: text("parentRunId"),
                run: text("testRunId"),
                tags: fields.texts("tags").unwrap_or_default(),
                project,
                branch,
                commit,
                environment,
            }
        })
    }

    fn target(self, kind: Kind) -> Result<Target, HttpError> {
        if let Some(id) = self.parent {
            return Ok(Target::Replace(runs::run_id(&id)?));
        }
        if let Some(id) = self.run {
            return Ok(Target::Add(runs::run_id(&id)?));
        }
        let name = self.name.unwrap_or_else(|| kind.fallback_name().to_owned());
        let parts = [&self.project, &self.branch, &self.commit];
        let parts = parts.into_iter().flatten().map(|part| format!(" [{part}]"));
        Ok(Target::New(NewRun {
            name: parts.fold(name, |name, part| name + &part),
            branch: self.branch,
            environment: self.environment,
            tags: self.tags,
        }))
    }
}

async fn import(
    state: ServerState,
    user: CurrentUser,
    project: String,
    source: Source,
    slot: Slot,
) -> Result<Reply, HttpError> {
    let kind = source.kind();
    let target = RunFields::check(&source.run())?.target(kind)?;
    let merged = matches!(target, Target::Replace(_));
    if let Target::Replace(id) | Target::Add(id) = target {
        pipeline::find_run(&**state.db().await?, &project, id).await?;
    }
    // A client that goes away does not stop this.
    let import = tokio::spawn(async move {
        let _slot = slot;
        let opening = state.clone();
        let report = blocking(move || source.open(&opening)).await?;
        pipeline::run(&state, &user, &project, target, report).await
    });
    let imported = import.await.map_err(HttpError::internal)??;
    let message = if merged {
        "Test results merged into existing run"
    } else {
        "Test results imported successfully"
    };
    Ok(ok(json!({
        "job": {
            "merged": merged,
            "sourceKind": kind.as_str(),
            "status": "completed",
            "importedResults": imported.results,
            "warningCount": imported.warnings.values().sum::<usize>(),
            "warnings": imported.warnings.iter()
                .map(|(message, count)| json!({"message": message, "count": count}))
                .collect::<Vec<_>>(),
        },
        "message": message,
        "testRun": imported.run,
    })))
}
