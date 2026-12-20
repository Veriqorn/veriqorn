use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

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
    let row = state.db.query_one(r#"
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
    "#, &[&project]).await.map_err(|_| ApiError(
        StatusCode::SERVICE_UNAVAILABLE, "MEMBERSHIP_READ_UNAVAILABLE", "Unable to list project members".into(),
    ))?;
    let members: Value = row.get(0);
    Ok(Json(json!({"projectId": project, "members": members})))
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
    let row = state.db.query_one(r#"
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
    "#, &[&request.actor_id, &request.user_id]).await.map_err(|_| ApiError(
        StatusCode::SERVICE_UNAVAILABLE, "MEMBERSHIP_READ_UNAVAILABLE", "Unable to list user project access".into(),
    ))?;
    if !row.get::<_, bool>(0) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "ADMIN_REQUIRED",
            "Administrator access required".into(),
        ));
    }
    let users: Value = row.get(1);
    Ok(Json(
        json!({"actorId": request.actor_id, "userId": request.user_id, "users": users}),
    ))
}
