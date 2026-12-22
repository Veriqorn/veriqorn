use super::{ApiError, AppState, constant_time_eq};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Error, GenericClient};

/// A new run. `start_time` is an ISO time, and `time_zone` is the zone that the
/// timestamp columns of the database are in.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRun {
    pub(crate) project_id: String,
    pub(crate) name: String,
    pub(crate) uuid: String,
    pub(crate) tags: Vec<String>,
    pub(crate) environment: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) start_time: String,
    pub(crate) time_zone: String,
}

pub async fn create_run(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<CreateRun>,
) -> Result<Json<Value>, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ));
    }
    if input.project_id != project {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT",
            "Project does not match".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let id = insert_run(&**writer, &input).await.map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Unable to create run".into(),
        )
    })?;
    Ok(Json(json!({"projectId": project, "id": id})))
}

/// Starts a run and returns its id.
pub(crate) async fn insert_run(
    db: &(impl GenericClient + Sync),
    run: &CreateRun,
) -> Result<i32, Error> {
    let tags = json!(run.tags).to_string();
    let row = db
        .query_one(
            r#"
        INSERT INTO test_run (name, status, "startTime", tags, environment, branch, uuid, "projectId")
        VALUES ($1, 'running', $2::text::timestamptz AT TIME ZONE $3, $4::text::json, $5, $6, $7, $8)
        RETURNING id
    "#,
            &[
                &run.name,
                &run.start_time,
                &run.time_zone,
                &tags,
                &run.environment,
                &run.branch,
                &run.uuid,
                &run.project_id,
            ],
        )
        .await?;
    Ok(row.get(0))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinishRun {
    project_id: String,
    status: String,
    end_time: String,
    time_zone: String,
}

pub async fn finish_run(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, i32)>,
    headers: HeaderMap,
    Json(input): Json<FinishRun>,
) -> Result<Json<Value>, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ));
    }
    if input.project_id != project || !["completed", "failed"].contains(&input.status.as_str()) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RUN_VALIDATION",
            "Invalid run update".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let finished = end_run(
        &**writer,
        &project,
        id,
        &input.status,
        &input.end_time,
        &input.time_zone,
    )
    .await
    .map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Unable to update run".into(),
        )
    })?;
    if !finished {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            "Run not found".into(),
        ));
    }
    Ok(Json(json!({"projectId": project, "id": id})))
}

/// Sets the final status and the end of a run. Returns `false` when the project
/// has no such run.
pub(crate) async fn end_run(
    db: &(impl GenericClient + Sync),
    project: &str,
    id: i32,
    status: &str,
    end_time: &str,
    time_zone: &str,
) -> Result<bool, Error> {
    let changed = db
        .execute(
            r#"
        UPDATE test_run SET status = $1, "endTime" = $2::text::timestamptz AT TIME ZONE $3
        WHERE id = $4 AND ("projectId" = $5 OR ($5 = 'default' AND "projectId" IS NULL))
    "#,
            &[&status, &end_time, &time_zone, &id, &project],
        )
        .await?;
    Ok(changed == 1)
}
