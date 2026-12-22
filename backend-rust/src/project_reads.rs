use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectListRequest {
    user_id: i32,
    include_archived: bool,
}

pub(super) async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ProjectListRequest>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let projects = fetch_projects(&state.db, request.user_id, request.include_archived)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "PROJECT_LIST_UNAVAILABLE",
                "Unable to list projects".into(),
            )
        })?;
    Ok(Json(
        json!({"userId": request.user_id, "includeArchived": request.include_archived, "projects": projects}),
    ))
}

/// Lists the projects an account can open. Archived projects are returned only
/// to platform administrators.
pub(crate) async fn fetch_projects(
    client: &Client,
    user_id: i32,
    include_archived: bool,
) -> Result<Value, Error> {
    let row = client
        .query_one(
            r#"
        SELECT COALESCE(json_agg(projects ORDER BY "isDefault" DESC, name ASC), '[]'::json)
        FROM (
            SELECT project.id, project.name, project.key, project.description,
                project."isDefault", project."isArchived", project."createdAt", project."updatedAt"
            FROM public.project AS project
            CROSS JOIN public."user" AS account
            WHERE account.id = $1
              AND (NOT project."isArchived" OR ($2 AND account.role = 'admin'))
              AND (account.role = 'admin' OR EXISTS (
                  SELECT 1 FROM public.project_membership AS membership
                  WHERE membership."projectId" = project.id AND membership."userId" = account.id
                    AND membership."projectRole" IN ('viewer', 'maintainer', 'owner')
              ))
        ) AS projects
    "#,
            &[&user_id, &include_archived],
        )
        .await?;
    Ok(row.get(0))
}
