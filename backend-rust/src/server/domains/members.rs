//! Project members and the platform-wide access report.

use crate::{
    member_reads, member_writes,
    server::{
        auth::{
            AdminUser, ProjectMaintainer, ProjectViewer, SessionOnly, admin_required,
            project::{self, ProjectRole},
        },
        db::Connection,
        error::HttpError,
        http::{JsonBody, Reply, ok},
        routes::Routes,
        state::ServerState,
        timestamps,
        validation::{check, query, row_id},
    },
};
use axum::{
    extract::{RawPathParams, State},
    http::{Method, Uri},
};
use serde_json::{Value, json};
use tokio_postgres::Transaction;

const MEMBERS: &str = "/api/v1/projects/{projectId}/members";
const MEMBER: &str = "/api/v1/projects/{projectId}/members/{userId}";
const OLD_MEMBERS: &str = "/api/v1/projects/{projectId}/memberships";
const OLD_MEMBER: &str = "/api/v1/projects/{projectId}/memberships/{userId}";
const TIMESTAMPS: &[&str] = &["createdAt", "updatedAt"];

pub fn routes() -> Routes {
    Routes::default()
        .get("/api/v1/projects/access/users", list_user_access)
        .get(MEMBERS, list)
        .post(MEMBERS, assign)
        .delete(MEMBER, remove)
        .legacy(Method::GET, OLD_MEMBERS, MEMBERS, list)
        .legacy(Method::POST, OLD_MEMBERS, MEMBERS, assign)
        .legacy(Method::DELETE, OLD_MEMBER, MEMBER, remove)
}

fn member_missing() -> HttpError {
    HttpError::not_found("MEMBER_NOT_FOUND", "Project member not found")
}

fn user_missing() -> HttpError {
    HttpError::not_found("USER_NOT_FOUND", "User not found")
}

async fn list(
    State(state): State<ServerState>,
    project: ProjectViewer,
) -> Result<Reply, HttpError> {
    let members = member_reads::fetch_members(&*state.db().await?, &project.project_id).await?;
    Ok(ok(timestamps::publish(members, TIMESTAMPS)))
}

/// Repeats the check of [`ProjectMaintainer`] in the transaction of a write.
async fn confirm_maintainer(
    transaction: &Transaction<'_>,
    project: &ProjectMaintainer,
) -> Result<(), HttpError> {
    let grant = project::confirm(transaction, &project.user, &project.project_id).await?;
    grant.require_active()?;
    grant.require(ProjectRole::Maintainer)
}

/// Adds a member or changes the role. Only an owner may grant the owner role or
/// change an owner; the statement checks that together with the write.
async fn assign(
    State(state): State<ServerState>,
    project: ProjectMaintainer,
    _: SessionOnly,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let (role, user_id) = check(
        &body,
        "PROJECT_VALIDATION",
        "Invalid project member payload",
        |fields| {
            (
                fields.required_one_of("projectRole", &["owner", "maintainer", "viewer"]),
                fields.required_positive_integer("userId"),
            )
        },
    )?;
    let user_id = i32::try_from(user_id).map_err(|_| user_missing())?;
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_maintainer(&transaction, &project).await?;
    let (outcome, member) = member_writes::save_member(
        &*transaction,
        &project.project_id,
        project.user.id,
        user_id,
        role,
    )
    .await?;
    transaction.commit().await?;
    match (outcome.as_str(), member) {
        ("saved", Some(member)) => Ok(ok(timestamps::publish(member, TIMESTAMPS))),
        ("user_not_found", _) => Err(user_missing()),
        ("forbidden", _) => Err(project::forbidden()),
        (outcome, _) => Err(HttpError::internal(format!(
            "unexpected membership outcome {outcome}"
        ))),
    }
}

async fn remove(
    State(state): State<ServerState>,
    project: ProjectMaintainer,
    params: RawPathParams,
) -> Result<Reply, HttpError> {
    let user_id = params
        .iter()
        .find(|(name, _)| *name == "userId")
        .map_or("", |(_, value)| value);
    let user_id = row_id(
        user_id,
        || HttpError::bad_request("INVALID_USER_ID", "Invalid user id"),
        member_missing,
    )?;
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_maintainer(&transaction, &project).await?;
    let outcome =
        member_writes::delete_member(&*transaction, &project.project_id, project.user.id, user_id)
            .await?;
    transaction.commit().await?;
    match outcome.as_str() {
        "removed" => Ok(ok(json!({
            "success": true,
            "userId": user_id,
            "projectId": project.project_id,
        }))),
        "member_not_found" => Err(member_missing()),
        _ => Err(project::forbidden()),
    }
}

async fn list_user_access(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let user_id = check(
        &query(&uri),
        "PROJECT_VALIDATION",
        "Invalid project access query",
        |fields| fields.positive_integer("userId"),
    )?;
    let user_id = match user_id.map(i32::try_from) {
        // No account can have an id this large.
        Some(Err(_)) => return Ok(ok(Value::Array(Vec::new()))),
        Some(Ok(id)) => Some(id),
        None => None,
    };
    let users = member_reads::fetch_user_access(&*state.db().await?, admin.id, user_id)
        .await?
        .ok_or_else(admin_required)?;
    Ok(ok(users))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;
    use serde_json::json;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_role_opens_a_project_to_its_member() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let path = format!("/api/v1/projects/{}", project["id"].as_str().unwrap());
        let members = format!("{path}/members");
        let role = |role: &str| json!({"userId": id, "projectRole": role});
        let rename = json!({"name": "Shop 2"});

        let refused = server.refusal("GET", &members, &user, Value::Null).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        server.data("POST", &members, &admin, role("viewer")).await;
        let listed = server.data("GET", &members, &user, Value::Null).await;
        assert_eq!(listed[0]["projectRole"], "viewer");
        let refused = server.refusal("PATCH", &path, &user, rename.clone()).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");

        server
            .data("POST", &members, &admin, role("maintainer"))
            .await;
        server.data("PATCH", &path, &user, rename).await;
        // A maintainer cannot become an owner on their own.
        let refused = server.refusal("POST", &members, &user, role("owner")).await;
        assert!(refused.starts_with("403"), "{refused}");

        let member = format!("{members}/{id}");
        server.data("DELETE", &member, &admin, Value::Null).await;
        let projects = server
            .data("GET", "/api/v1/projects", &user, Value::Null)
            .await;
        assert_eq!(projects, json!([]));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let members = format!(
            "/api/v1/projects/{}/members",
            project["id"].as_str().unwrap()
        );
        let maintainer = json!({"userId": id, "projectRole": "maintainer"});
        let withdraw = format!(r#"DELETE FROM public.project_membership WHERE "userId" = {id}"#);
        server
            .data(
                "POST",
                &members,
                &admin,
                json!({"userId": 1, "projectRole": "viewer"}),
            )
            .await;
        for (method, path, body) in [
            (
                "POST",
                members.clone(),
                json!({"userId": 1, "projectRole": "maintainer"}),
            ),
            ("DELETE", format!("{members}/1"), Value::Null),
        ] {
            server
                .data("POST", &members, &admin, maintainer.clone())
                .await;
            let refused = server
                .refusal_after(&withdraw, method, &path, &user, body)
                .await;
            assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{method}");
        }
        let left = server.data("GET", &members, &admin, Value::Null).await;
        assert_eq!(left.as_array().unwrap().len(), 1);
        assert_eq!(left[0]["projectRole"], "viewer");
    }
}
