//! Numbers of test cases. A project reserves one for a new test, and the reports
//! claim it later.

use crate::{
    server::{
        auth::{
            ProjectMaintainer, ProjectViewer,
            project::{self, ProjectRole},
        },
        error::HttpError,
        http::{JsonBody, Reply, ok},
        routes::Routes,
        state::ServerState,
        timestamps::publish,
        validation::{check, query},
    },
    test_case_ids::{fetch_ids, reserve},
};
use axum::{extract::State, http::Uri};

const VALIDATION: &str = "TEST_CASE_ID_VALIDATION";
const STATUSES: &[&str] = &["reserved", "claimed", "conflicted"];
const TIMESTAMPS: &[&str] = &[
    "claimedAt",
    "lastSeenAt",
    "lastConflictAt",
    "createdAt",
    "updatedAt",
];
/// The columns with the identity and the name are `varchar(400)`.
const LENGTH: usize = 400;

pub fn routes() -> Routes {
    Routes::default()
        .get("/api/v1/projects/{projectId}/test-case-ids", list)
        .post(
            "/api/v1/projects/{projectId}/test-case-ids/reservations",
            create,
        )
}

async fn list(
    State(state): State<ServerState>,
    access: ProjectViewer,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let query = query(&uri);
    let status = query["status"].as_str().unwrap_or_default();
    if !status.is_empty() && !STATUSES.contains(&status) {
        let message = "Invalid test case ID status";
        return Err(HttpError::bad_request(VALIDATION, message));
    }
    let db = state.db().await?;
    let ids = fetch_ids(&**db, &access.project_id, status).await?;
    Ok(ok(publish(ids, TIMESTAMPS)))
}

async fn create(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let message = "Invalid test case ID reservation payload";
    let (identity, name) = check(&body, VALIDATION, message, |fields| {
        let identity = fields.text("testIdentity").trim().min(1).max(LENGTH);
        let identity = identity.storable().required();
        let name = fields.text("testName").trim().min(1).max(LENGTH);
        (identity, name.storable().optional())
    })?;
    let project = &access.project_id;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project, role).await?;
    let user = access.user.id.to_string();
    let reserved = reserve(&*transaction, project, &identity, name.as_deref(), &user).await?;
    transaction.commit().await?;
    Ok(ok(publish(reserved, TIMESTAMPS)))
}
