use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

pub(super) async fn list(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let members = fetch_members(&state.db, &project).await.map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "MEMBERSHIP_READ_UNAVAILABLE",
            "Unable to list project members".into(),
        )
    })?;
    Ok(Json(json!({"projectId": project, "members": members})))
}

/// Lists project members, oldest membership first.
pub(crate) async fn fetch_members(client: &Client, project: &str) -> Result<Value, Error> {
    let row = client.query_one(r#"
        SELECT COALESCE(json_agg(members ORDER BY "createdAt" ASC), '[]'::json) FROM (
            SELECT member."userId", COALESCE(NULLIF(account.name, ''), 'Unknown') AS "userName",
                   COALESCE(NULLIF(account.email, ''), 'unknown@example.com') AS "userEmail",
                   member."projectId", COALESCE(NULLIF(project.name, ''), 'Unknown project') AS "projectName",
                   member."projectRole", member."createdAt", member."updatedAt"
            FROM public.project_membership AS member
            LEFT JOIN public."user" AS account ON account.id = member."userId"
            LEFT JOIN public.project AS project ON project.id = member."projectId"
            WHERE member."projectId" = $1
        ) AS members
    "#, &[&project]).await?;
    Ok(row.get(0))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UserAccessRequest {
    actor_id: i32,
    user_id: Option<i32>,
}

pub(super) async fn list_user_access(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<UserAccessRequest>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let users = fetch_user_access(&state.db, request.actor_id, request.user_id)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "MEMBERSHIP_READ_UNAVAILABLE",
                "Unable to list user project access".into(),
            )
        })?
        .ok_or_else(|| {
            ApiError(
                StatusCode::FORBIDDEN,
                "ADMIN_REQUIRED",
                "Administrator access required".into(),
            )
        })?;
    Ok(Json(
        json!({"actorId": request.actor_id, "userId": request.user_id, "users": users}),
    ))
}

/// Lists accounts with their memberships, or `None` when the actor is not a
/// platform administrator.
pub(crate) async fn fetch_user_access(
    client: &Client,
    actor_id: i32,
    user_id: Option<i32>,
) -> Result<Option<Value>, Error> {
    let row = client.query_one(r#"
        WITH admin AS (SELECT id FROM public."user" WHERE id = $1 AND role = 'admin')
        SELECT EXISTS(SELECT 1 FROM admin), COALESCE(json_agg(users ORDER BY "userId"), '[]'::json)
        FROM (
            SELECT account.id AS "userId", account.name AS "userName", account.email AS "userEmail",
                account.role AS "platformRole", COALESCE((
                    SELECT json_agg(json_build_object('projectId', member."projectId",
                        'projectName', COALESCE(NULLIF(project.name, ''), 'Unknown project'),
                        'projectRole', member."projectRole", 'isArchived', COALESCE(project."isArchived", false))
                        ORDER BY member."createdAt" ASC)
                    FROM public.project_membership AS member
                    LEFT JOIN public.project AS project ON project.id = member."projectId"
                    WHERE member."userId" = account.id
                ), '[]'::json) AS memberships
            FROM admin CROSS JOIN public."user" AS account
            WHERE $2::integer IS NULL OR account.id = $2
        ) AS users
    "#, &[&actor_id, &user_id]).await?;
    Ok(row.get::<_, bool>(0).then(|| row.get(1)))
}
