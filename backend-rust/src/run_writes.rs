use super::{ApiError, AppState, constant_time_eq};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRun {
    project_id: String,
    name: String,
    uuid: String,
    tags: Vec<String>,
    environment: Option<String>,
    branch: Option<String>,
    start_time: String,
    time_zone: String,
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
    let tags = json!(input.tags);
    let row = writer.query_one(r#"INSERT INTO test_run (name, status, "startTime", tags, environment, branch, uuid, "projectId")
        VALUES ($1, 'running', $2::text::timestamptz AT TIME ZONE $3, $4::jsonb::json, $5, $6, $7, $8) RETURNING id"#,
        &[&input.name, &input.start_time, &input.time_zone, &tags, &input.environment, &input.branch, &input.uuid, &project]).await
        .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Unable to create run".into()))?;
    let id: i32 = row.get(0);
    Ok(Json(json!({"projectId": project, "id": id})))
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
    let row = writer.query_opt(r#"UPDATE test_run SET status = $1, "endTime" = $2::text::timestamptz AT TIME ZONE $3
      WHERE id = $4 AND ("projectId" = $5 OR ($5 = 'default' AND "projectId" IS NULL)) RETURNING id"#,
      &[&input.status, &input.end_time, &input.time_zone, &id, &project]).await
      .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Unable to update run".into()))?;
    if row.is_none() {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            "Run not found".into(),
        ));
    }
    Ok(Json(json!({"projectId": project, "id": id})))
}
