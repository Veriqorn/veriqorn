use super::{ApiError, AppState, constant_time_eq};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde_json::Value;
use std::collections::HashMap;
use tokio_postgres::{Error, GenericClient};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reservation {
    test_identity: String,
    test_name: Option<String>,
    reserved_by: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    test_case_id: String,
    test_identity: String,
    test_name: Option<String>,
}

pub async fn observe_test_case_id(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Observation>,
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
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let id = input.test_case_id.trim();
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "TEST_CASE_ID_VALIDATION",
            "Invalid test case ID".into(),
        ));
    }
    let identity = input.test_identity.trim();
    let name = input
        .test_name
        .as_ref()
        .filter(|v| !v.is_empty())
        .map(|v| v.trim());
    let owner = observe(&**writer, &project_id, id, identity, name)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to observe test case ID".into(),
            )
        })?;
    Ok(Json(
        serde_json::json!({ "status": if owner == identity { "claimed" } else { "conflict" }, "ownerIdentity": owner }),
    ))
}

/// Notes that a report has a test with this id and returns the identity of the
/// test that owns the id. Another identity than the given one is a conflict.
///
/// The caller passes trimmed values that fit the columns: digits for `id`.
pub(crate) async fn observe(
    db: &(impl GenericClient + Sync),
    project: &str,
    id: &str,
    identity: &str,
    name: Option<&str>,
) -> Result<String, Error> {
    let row = db.query_one(r#"
      INSERT INTO test_case_id_registry ("projectId", "testCaseId", "testIdentity", "testName", status, "claimedAt", "lastSeenAt", "conflictCount")
      VALUES ($1, $2, $3, $4, 'claimed', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, 0)
      ON CONFLICT ("projectId", "testCaseId") DO UPDATE SET
        status = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN CASE WHEN test_case_id_registry."conflictCount" > 0 THEN 'conflicted' ELSE 'claimed' END ELSE 'conflicted' END,
        "claimedAt" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN COALESCE(test_case_id_registry."claimedAt", CURRENT_TIMESTAMP) ELSE test_case_id_registry."claimedAt" END,
        "lastSeenAt" = CURRENT_TIMESTAMP,
        "testName" = CASE WHEN test_case_id_registry."testIdentity" = $3 AND $4::text IS NOT NULL THEN $4 ELSE test_case_id_registry."testName" END,
        "conflictCount" = test_case_id_registry."conflictCount" + CASE WHEN test_case_id_registry."testIdentity" = $3 THEN 0 ELSE 1 END,
        "lastConflictingIdentity" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN test_case_id_registry."lastConflictingIdentity" ELSE $3 END,
        "lastConflictingName" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN test_case_id_registry."lastConflictingName" ELSE $4 END,
        "lastConflictAt" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN test_case_id_registry."lastConflictAt" ELSE CURRENT_TIMESTAMP END,
        "updatedAt" = CURRENT_TIMESTAMP
      RETURNING "testIdentity" AS owner
    "#, &[&project, &id, &identity, &name]).await?;
    Ok(row.get("owner"))
}

pub async fn reserve_test_case_id(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Reservation>,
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
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let identity = input.test_identity.trim();
    let name = input
        .test_name
        .as_ref()
        .filter(|v| !v.is_empty())
        .map(|v| v.trim());
    let reservation = reserve(&**writer, &project_id, identity, name, &input.reserved_by)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to reserve test case ID".into(),
            )
        })?;
    Ok(Json(reservation))
}

/// Gives the next free number of the project to a test and returns the row.
/// The caller passes trimmed values that fit the columns.
pub(crate) async fn reserve(
    db: &(impl GenericClient + Sync),
    project: &str,
    identity: &str,
    name: Option<&str>,
    reserved_by: &str,
) -> Result<Value, Error> {
    loop {
        let row = db
            .query_one(
                r#"
            INSERT INTO test_case_id_sequence ("projectId", "nextValue") VALUES ($1, 2)
            ON CONFLICT ("projectId") DO UPDATE SET "nextValue" = test_case_id_sequence."nextValue" + 1
            RETURNING "nextValue" - 1 AS id
        "#,
                &[&project],
            )
            .await?;
        let id: i64 = row.get("id");
        let inserted = db
            .query_opt(
                r#"
            INSERT INTO test_case_id_registry ("projectId", "testCaseId", "testIdentity", "testName", status,
                "reservedBy", "lastSeenAt", "conflictCount", "createdAt", "updatedAt")
            VALUES ($1, $2, $3, $4, 'reserved', $5, CURRENT_TIMESTAMP, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)
            ON CONFLICT ("projectId", "testCaseId") DO NOTHING
            RETURNING to_json(test_case_id_registry) AS payload
        "#,
                &[&project, &id.to_string(), &identity, &name, &reserved_by],
            )
            .await?;
        if let Some(row) = inserted {
            return Ok(row.get("payload"));
        }
        // Reports have brought their own numbers. There can be thousands in a
        // row, so go to the first gap after them.
        db.execute(
            r#"
            WITH taken AS (
                SELECT "testCaseId"::bigint AS id FROM test_case_id_registry
                WHERE "projectId" = $1 AND "testCaseId" ~ '^[1-9][0-9]{0,17}$'
            ), gap AS (
                SELECT min(id) + 1 AS id FROM taken
                WHERE id >= $2 AND NOT EXISTS (SELECT 1 FROM taken AS next WHERE next.id = taken.id + 1)
            )
            UPDATE test_case_id_sequence AS sequence
            SET "nextValue" = GREATEST(sequence."nextValue", gap.id)
            FROM gap WHERE sequence."projectId" = $1
        "#,
            &[&project, &id],
        )
        .await?;
    }
}

pub async fn get_test_case_ids(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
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
    let status = query.get("status").map(String::as_str).unwrap_or("");
    if !["", "reserved", "claimed", "conflicted"].contains(&status) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "TEST_CASE_ID_VALIDATION",
            "Invalid status".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let ids = fetch_ids(&*state.db, &project_id, status)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to list test case IDs".into(),
            )
        })?;
    Ok(Json(ids))
}

/// Lists the ids of a project, the last changed first. An empty `status` means
/// all of them.
pub(crate) async fn fetch_ids(
    db: &(impl GenericClient + Sync),
    project: &str,
    status: &str,
) -> Result<Value, Error> {
    let row = db
        .query_one(
            r#"
        SELECT COALESCE(json_agg(to_json(r) ORDER BY r."updatedAt" DESC, r.id ASC), '[]'::json) AS payload
        FROM test_case_id_registry AS r
        WHERE r."projectId" = $1 AND ($2::text = '' OR r.status = $2)
    "#,
            &[&project, &status],
        )
        .await?;
    Ok(row.get("payload"))
}
