use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Error, GenericClient};

const ACTOR_PERMISSIONS: &str = r#"
WITH permissions AS MATERIALIZED (
    SELECT account.role::text = 'admin' OR COALESCE(member."projectRole"::text = 'owner', FALSE) AS owner,
           account.role::text = 'admin' OR COALESCE(member."projectRole"::text IN ('owner', 'maintainer'), FALSE) AS manager
    FROM public."user" AS account
    JOIN public.project AS project ON project.id = $1 AND NOT project."isArchived"
    LEFT JOIN public.project_membership AS member ON member."userId" = account.id AND member."projectId" = project.id
    WHERE account.id = $3
)
"#;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MembershipRole {
    Owner,
    Maintainer,
    Viewer,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Assignment {
    actor_id: i32,
    user_id: i32,
    project_role: MembershipRole,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Removal {
    actor_id: i32,
    user_id: i32,
}

fn writer(state: &AppState) -> Result<&tokio_postgres::Client, ApiError> {
    state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_WRITES_DISABLED",
            "Rust writes are disabled".into(),
        )
    })
}

fn write_failed(_: tokio_postgres::Error) -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "MEMBERSHIP_WRITE_FAILED",
        "Unable to modify project membership".into(),
    )
}

pub(super) async fn assign(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Assignment>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let role = match input.project_role {
        MembershipRole::Owner => "owner",
        MembershipRole::Maintainer => "maintainer",
        MembershipRole::Viewer => "viewer",
    };
    let (outcome, member) = save_member(
        writer(&state)?,
        &project,
        input.actor_id,
        input.user_id,
        role,
    )
    .await
    .map_err(write_failed)?;
    Ok(Json(
        json!({"projectId": project, "userId": input.user_id, "outcome": outcome, "member": member}),
    ))
}

/// Adds a member or changes the role, with the actor's rights checked in the
/// same statement. The outcome is `saved`, `forbidden` or `user_not_found`.
pub(crate) async fn save_member(
    client: &impl GenericClient,
    project: &str,
    actor_id: i32,
    user_id: i32,
    role: &str,
) -> Result<(String, Option<Value>), Error> {
    let sql = format!(
        r#"{ACTOR_PERMISSIONS},
        saved AS (
            INSERT INTO public.project_membership AS member ("projectId", "userId", "projectRole")
            SELECT $1, account.id, $4::text::public.project_membership_projectrole_enum
            FROM public."user" AS account CROSS JOIN permissions
            WHERE account.id = $2 AND permissions.manager AND ($4 <> 'owner' OR permissions.owner)
            ON CONFLICT ("projectId", "userId") DO UPDATE
            SET "projectRole" = EXCLUDED."projectRole",
                "updatedAt" = CASE WHEN EXCLUDED."projectRole" = member."projectRole" THEN member."updatedAt" ELSE now() END
            WHERE member."projectRole"::text <> 'owner' OR (SELECT owner FROM permissions)
            RETURNING "userId", "projectId", "projectRole", "createdAt", "updatedAt"
        )
        SELECT CASE
            WHEN NOT COALESCE((SELECT manager AND ($4 <> 'owner' OR owner) FROM permissions), FALSE) THEN 'forbidden'
            WHEN NOT EXISTS(SELECT 1 FROM public."user" WHERE id = $2) THEN 'user_not_found'
            WHEN NOT EXISTS(SELECT 1 FROM saved) THEN 'forbidden'
            ELSE 'saved' END,
            (SELECT json_build_object('userId', saved."userId", 'projectId', saved."projectId", 'projectRole', saved."projectRole",
                       'userName', account.name, 'userEmail', account.email, 'projectName', project.name,
                       'createdAt', saved."createdAt", 'updatedAt', saved."updatedAt")
             FROM saved JOIN public."user" AS account ON account.id = saved."userId"
                        JOIN public.project AS project ON project.id = saved."projectId")
    "#
    );
    let row = client
        .query_one(&sql, &[&project, &user_id, &actor_id, &role])
        .await?;
    Ok((row.get(0), row.get(1)))
}

pub(super) async fn remove(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Removal>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let outcome = delete_member(writer(&state)?, &project, input.actor_id, input.user_id)
        .await
        .map_err(write_failed)?;
    Ok(Json(
        json!({"projectId": project, "userId": input.user_id, "outcome": outcome}),
    ))
}

/// Removes a member, with the actor's rights checked in the same statement.
/// The outcome is `removed`, `forbidden` or `member_not_found`.
pub(crate) async fn delete_member(
    client: &impl GenericClient,
    project: &str,
    actor_id: i32,
    user_id: i32,
) -> Result<String, Error> {
    let sql = format!(
        r#"{ACTOR_PERMISSIONS},
        removed AS (
            DELETE FROM public.project_membership AS member USING permissions
            WHERE member."projectId" = $1 AND member."userId" = $2 AND permissions.manager
              AND (member."projectRole"::text <> 'owner' OR permissions.owner)
            RETURNING member.id
        )
        SELECT CASE
            WHEN NOT COALESCE((SELECT manager FROM permissions), FALSE) THEN 'forbidden'
            WHEN EXISTS(SELECT 1 FROM removed) THEN 'removed'
            WHEN EXISTS(SELECT 1 FROM public.project_membership WHERE "projectId" = $1 AND "userId" = $2) THEN 'forbidden'
            ELSE 'member_not_found' END
    "#
    );
    let row = client
        .query_one(&sql, &[&project, &user_id, &actor_id])
        .await?;
    Ok(row.get(0))
}
