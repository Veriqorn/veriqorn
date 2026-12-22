//! The routes of a run whose path does not name the project: links to traces,
//! and the old paths under `/test-results`.

use super::{attachments, results, trace};
use crate::server::{
    auth::{
        self, CurrentUser,
        project::{DEFAULT_PROJECT_ID, ProjectRole},
    },
    error::HttpError,
    http::Reply,
    state::ServerState,
    validation::query,
};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Uri, header::CACHE_CONTROL},
    response::Response,
};

pub async fn old_results(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(run): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Reply, HttpError> {
    let project = old_project(&state, &user, &uri).await?;
    results::page(&state, &project, &user, &run, &headers).await
}

pub async fn old_attachment(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path((run, id)): Path<(String, String)>,
    uri: Uri,
) -> Result<Response, HttpError> {
    let project = old_project(&state, &user, &uri).await?;
    attachments::send(&state, &project, &run, &id).await
}

/// An old path names the project in the query, or means the default one.
async fn old_project(
    state: &ServerState,
    user: &CurrentUser,
    uri: &Uri,
) -> Result<String, HttpError> {
    let query = query(uri);
    let project = query["projectId"]
        .as_str()
        .filter(|project| !project.is_empty());
    viewer_of(state, user, project.unwrap_or(DEFAULT_PROJECT_ID)).await
}

/// The check of `ProjectViewer` for a project that is not in the path.
async fn viewer_of(
    state: &ServerState,
    user: &CurrentUser,
    project: &str,
) -> Result<String, HttpError> {
    let grant = auth::project::grant(state, user, project).await?;
    grant.require_active()?;
    grant.require(ProjectRole::Viewer)?;
    Ok(grant.project_id)
}

/// The content of a trace for the viewer. The token names the file, and only the
/// account that it was made for can use it, with a session of its own.
pub async fn trace_file(
    user: Result<CurrentUser, HttpError>,
    State(state): State<ServerState>,
    Path(token): Path<String>,
) -> Result<Response, HttpError> {
    // A dead link is reported also to a caller without a session, as in Bun.
    let grant = trace::verify(&state.config, &token).ok_or_else(|| {
        HttpError::unauthorized("TRACE_TOKEN_INVALID", "Invalid or expired trace token")
    })?;
    let user = user?;
    if user.id.to_string() != grant.user_id {
        return Err(HttpError::forbidden(
            "TRACE_FORBIDDEN",
            "Trace token is not valid for this user",
        ));
    }
    let project = viewer_of(&state, &user, &grant.project_id).await?;
    let found = attachments::find(&state, &project, grant.run_id, &grant.attachment_id);
    let file = found
        .await?
        .ok_or_else(|| HttpError::not_found("TRACE_NOT_FOUND", "Trace attachment not found"))?;
    if !file.is_trace() {
        return Err(HttpError::forbidden(
            "TRACE_FORBIDDEN",
            "Attachment is not a Playwright trace",
        ));
    }
    let disposition = attachments::disposition("attachment", &file.file_name());
    let body = file.open(&state).await?.ok_or_else(|| {
        HttpError::not_found("TRACE_CONTENT_NOT_FOUND", "Trace content not available")
    })?;
    let content_type = HeaderValue::from_static("application/zip");
    let mut response = attachments::file_response(&state, content_type, disposition, body);
    response.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests;
