use super::{ApiError, AppState, constant_time_eq};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio_postgres::Client;

const JOB_RESPONSE_SQL: &str = r#"
    SELECT jsonb_build_object(
        'jobId', id, 'parentRunId', "parentRunId", 'childRunId', "childRunId",
        'projectId', "projectId", 'status', status, 'framework', framework,
        'executionMode', "executionMode", 'selectionMode', "selectionMode",
        'selectors', selectors, 'createdAt', "createdAt", 'updatedAt', "updatedAt",
        'startedAt', "startedAt", 'completedAt', "completedAt", 'message', message
    ) AS payload FROM test_rerun_job WHERE id = $1::text::uuid AND "projectId" = $2
"#;

fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Ok(());
    }
    Err(ApiError(
        StatusCode::UNAUTHORIZED,
        "UNAUTHORIZED",
        "Internal authorization required".into(),
    ))
}

fn not_found() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "RERUN_NOT_FOUND",
        "Rerun job not found".into(),
    )
}

fn update_failed(error: tokio_postgres::Error) -> ApiError {
    if let Some(code) = error.code() {
        eprintln!("PostgreSQL rerun update failed (SQLSTATE {})", code.code());
    } else {
        eprintln!("PostgreSQL rerun update failed: {error}");
    }
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "Unable to update rerun job".into(),
    )
}

async fn read_job(
    db: &Client,
    job: &str,
    project: &str,
) -> Result<Option<Value>, tokio_postgres::Error> {
    db.query_opt(JOB_RESPONSE_SQL, &[&job, &project])
        .await
        .map(|row| row.map(|row| row.get("payload")))
}

pub async fn get_job(
    State(state): State<AppState>,
    Path((project, job)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorize(&state, &headers)?;
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    // Existing readers treat malformed IDs like a missing job.
    read_job(&state.db, &job, &project)
        .await
        .map_err(|error| {
            if error.code() == Some(&tokio_postgres::error::SqlState::INVALID_TEXT_REPRESENTATION) {
                return not_found();
            }
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to read rerun".into(),
            )
        })?
        .map(Json)
        .ok_or_else(not_found)
}

pub async fn create_job(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    authorize(&state, &headers)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    if input.get("projectId").and_then(Value::as_str) != Some(project.as_str()) {
        return Err(not_found());
    }
    // Preserve the two separate TypeORM saves: a failure of the item insert leaves the job.
    let row = writer
        .query_one(
            r#"
        INSERT INTO test_rerun_job ("parentRunId", "projectId", "requestedByUserId", status,
            framework, "executionMode", "selectionMode", "triggerMode", "executionProfileId",
            selectors, metadata, "createdAt", "updatedAt")
        VALUES ((($1::jsonb)->>'parentRunId')::integer, $2, ($1::jsonb)->>'requestedByUserId', 'queued',
            ($1::jsonb)->>'framework', ($1::jsonb)->>'executionMode', ($1::jsonb)->>'selectionMode', ($1::jsonb)->>'triggerMode',
            ($1::jsonb)->>'executionProfileId', (($1::jsonb)->'selectors')::json, (($1::jsonb)->'metadata')::json,
            (($1::jsonb)->>'createdAt')::timestamptz AT TIME ZONE (($1::jsonb)->>'timeZone'),
            (($1::jsonb)->>'updatedAt')::timestamptz AT TIME ZONE (($1::jsonb)->>'timeZone'))
        RETURNING id::text
    "#,
            &[&input, &project],
        )
        .await
        .map_err(update_failed)?;
    let id: String = row.get(0);
    writer.execute(r#"
        INSERT INTO test_rerun_job_item ("rerunJobId", "selectorKind", "selectorValue", "testResultId", status, "createdAt", "updatedAt")
        SELECT $2::text::uuid, selector->>'kind', selector->>'value', NULLIF(selector->>'testResultId', '')::uuid, 'queued',
            (($1::jsonb)->>'createdAt')::timestamptz AT TIME ZONE (($1::jsonb)->>'timeZone'),
            (($1::jsonb)->>'updatedAt')::timestamptz AT TIME ZONE (($1::jsonb)->>'timeZone')
        FROM jsonb_array_elements(($1::jsonb)->'selectors') selector
    "#, &[&input, &id]).await.map_err(update_failed)?;
    Ok(Json(serde_json::json!({"id": id})))
}

pub async fn finalize_dispatch(
    State(state): State<AppState>,
    Path((project, job)): Path<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &headers)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let status = input.get("status").and_then(Value::as_str);
    if !matches!(status, Some("queued" | "running" | "failed"))
        || !input.get("metadata").is_some_and(Value::is_object)
        || input.get("updatedAt").and_then(Value::as_str).is_none()
        || input.get("timeZone").and_then(Value::as_str).is_none()
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RERUN_VALIDATION",
            "Invalid rerun dispatch result".into(),
        ));
    }
    // Dispatch leaves the item rows unchanged. A late receipt must not replace a
    // status already recorded by a cancellation or a CI callback.
    writer
        .execute(
            r#"
        UPDATE test_rerun_job SET status = $1::jsonb->>'status',
            message = COALESCE($1::jsonb->>'message', message),
            metadata = ($1::jsonb->'metadata')::json,
            "startedAt" = COALESCE("startedAt",
                ($1::jsonb->>'startedAt')::timestamptz AT TIME ZONE ($1::jsonb->>'timeZone')),
            "completedAt" = COALESCE("completedAt",
                ($1::jsonb->>'completedAt')::timestamptz AT TIME ZONE ($1::jsonb->>'timeZone')),
            "updatedAt" = ($1::jsonb->>'updatedAt')::timestamptz AT TIME ZONE ($1::jsonb->>'timeZone')
        WHERE id = $2::text::uuid AND "projectId" = $3 AND status = 'queued'
    "#,
            &[&input, &job, &project],
        )
        .await
        .map_err(update_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusUpdate {
    status: String,
    message: Option<String>,
    // Keep pg's integer parsing and errors at the job write, after item writes.
    child_run_id: Option<String>,
    meta: Option<Value>,
    time_zone: String,
}

fn object_entries(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        Value::Array(array) => array
            .into_iter()
            .enumerate()
            .map(|(index, value)| (index.to_string(), value))
            .collect(),
        Value::String(string) => string
            .chars()
            .enumerate()
            .map(|(index, value)| (index.to_string(), Value::String(value.to_string())))
            .collect(),
        _ => Map::new(),
    }
}

pub async fn update_status(
    State(state): State<AppState>,
    Path((project, job)): Path<(String, String)>,
    headers: HeaderMap,
    Json(update): Json<StatusUpdate>,
) -> Result<Json<Value>, ApiError> {
    authorize(&state, &headers)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let status = update.status.as_str();
    let terminal = matches!(status, "canceled" | "completed" | "failed");
    if !terminal && !matches!(status, "queued" | "running") {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RERUN_VALIDATION",
            "status is required and must be a valid rerun status".into(),
        ));
    }

    let row = writer.query_opt(r#"
        SELECT status, metadata, "startedAt" IS NULL AS needs_start,
            date_trunc('milliseconds', clock_timestamp() AT TIME ZONE $3)::text AS now,
            ARRAY(SELECT item.id::text FROM test_rerun_job_item item
                WHERE item."rerunJobId" = job.id AND item.status IN ('queued', 'running')) AS active_items
        FROM test_rerun_job job WHERE id = $1::text::uuid AND "projectId" = $2
    "#, &[&job, &project, &update.time_zone]).await.map_err(update_failed)?.ok_or_else(not_found)?;
    let current: &str = row.get("status");
    let allowed = match current {
        "queued" => matches!(status, "canceled" | "failed" | "running"),
        "running" => terminal,
        _ => false,
    };
    if current != status && !allowed {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RERUN_INVALID_TRANSITION",
            format!("Invalid rerun job transition '{current}' -> '{status}'"),
        ));
    }

    let now: &str = row.get("now");
    let start_now = status == "running" && row.get::<_, bool>("needs_start");
    let active_items: Vec<String> = row.get("active_items");
    let metadata = update
        .meta
        .filter(|value| value.is_object() || value.is_array())
        .map(|meta| {
            let mut merged = object_entries(
                row.get::<_, Option<Value>>("metadata")
                    .unwrap_or(Value::Null),
            );
            merged.extend(object_entries(meta));
            Value::Object(merged)
        });

    // The legacy service saves active items as a group before saving the job.
    // Keep each statement independent so a later job failure leaves those items persisted.
    if terminal && !active_items.is_empty() {
        writer.execute(r#"
            UPDATE test_rerun_job_item item
            SET status = $1, message = COALESCE(NULLIF($2, ''), item.message), "updatedAt" = $3::text::timestamp
            FROM test_rerun_job job
            WHERE job.id = $4::text::uuid AND job."projectId" = $5
              AND item."rerunJobId" = job.id AND item.id = ANY($6::text[]::uuid[])
        "#, &[&status, &update.message, &now, &job, &project, &active_items]).await.map_err(update_failed)?;
    }

    writer.execute(r#"
        UPDATE test_rerun_job SET status = $1::text, "updatedAt" = $2::text::timestamp,
            "startedAt" = CASE WHEN $8 THEN $2::text::timestamp ELSE "startedAt" END,
            "completedAt" = CASE WHEN $1::text IN ('canceled', 'completed', 'failed') THEN $2::text::timestamp ELSE "completedAt" END,
            message = COALESCE($3, message), "childRunId" = COALESCE($4::text::integer, "childRunId"),
            metadata = COALESCE($5::json, metadata)
        WHERE id = $6::text::uuid AND "projectId" = $7
    "#, &[&status, &now, &update.message, &update.child_run_id, &metadata, &job, &project, &start_now]).await.map_err(update_failed)?;

    read_job(writer, &job, &project)
        .await
        .map_err(update_failed)?
        .map(Json)
        .ok_or_else(not_found)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelRequest {
    requested_by_user_id: Option<String>,
    time_zone: String,
}

pub async fn cancel_job(
    State(state): State<AppState>,
    Path((project, job)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<CancelRequest>,
) -> Result<Json<Value>, ApiError> {
    authorize(&state, &headers)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;

    let row = writer.query_opt(r#"
        SELECT status,
            date_trunc('milliseconds', clock_timestamp() AT TIME ZONE $3)::text AS now,
            ARRAY(SELECT item.id::text FROM test_rerun_job_item item
                WHERE item."rerunJobId" = job.id AND item.status IN ('queued', 'running')) AS active_items,
            jsonb_build_object(
                'jobId', job.id, 'parentRunId', job."parentRunId", 'childRunId', job."childRunId",
                'projectId', job."projectId", 'status', job.status, 'framework', job.framework,
                'executionMode', job."executionMode", 'selectionMode', job."selectionMode",
                'selectors', job.selectors, 'createdAt', job."createdAt", 'updatedAt', job."updatedAt",
                'startedAt', job."startedAt", 'completedAt', job."completedAt", 'message', job.message
            ) AS payload
        FROM test_rerun_job job WHERE job.id = $1::text::uuid AND job."projectId" = $2
    "#, &[&job, &project, &request.time_zone]).await.map_err(update_failed)?.ok_or_else(not_found)?;

    let current: &str = row.get("status");
    if current == "canceled" {
        return Ok(Json(row.get("payload")));
    }
    if matches!(current, "completed" | "failed") {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "RERUN_INVALID_STATE",
            format!("Cannot cancel rerun job in status '{current}'"),
        ));
    }

    let now: &str = row.get("now");
    let message = request
        .requested_by_user_id
        .filter(|user_id| !user_id.is_empty())
        .map(|user_id| format!("Canceled by {user_id}"))
        .unwrap_or_else(|| "Canceled by user".into());
    let active_items: Vec<String> = row.get("active_items");

    // TypeORM cascades the loaded items while saving the parent, so those updates share one transaction.
    writer
        .query(
            r#"
        WITH updated_job AS (
            UPDATE test_rerun_job SET status = 'canceled', message = $1,
                "completedAt" = $2::text::timestamp, "updatedAt" = $2::text::timestamp
            WHERE id = $3::text::uuid AND "projectId" = $4
            RETURNING id
        ), updated_items AS (
            UPDATE test_rerun_job_item item
            SET status = 'canceled', message = $1, "updatedAt" = $2::text::timestamp
            FROM updated_job
            WHERE item."rerunJobId" = updated_job.id
              AND item.id = ANY($5::text[]::uuid[])
            RETURNING item.id
        ) SELECT id FROM updated_job
    "#,
            &[&message, &now, &job, &project, &active_items],
        )
        .await
        .map_err(update_failed)?;

    read_job(writer, &job, &project)
        .await
        .map_err(update_failed)?
        .map(Json)
        .ok_or_else(not_found)
}
