use crate::{ApiError, AppState, index_catalog, require_internal_token};
use axum::{
    Json,
    extract::{FromRequest, Path, Request, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_TERMINAL_SNAPSHOT_BYTES: usize = 64 * 1024;
// In a native JSON serializer, quotes, reverse solidus and allowed JSON whitespace expand by at
// most two bytes per raw catalog byte. Allow room for the snapshot, identifiers and JSON framing.
pub(super) const MAX_TERMINAL_BODY_BYTES: usize =
    4 * index_catalog::MAX_CATALOG_BYTES + 2 * MAX_TERMINAL_SNAPSHOT_BYTES;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EnqueueRequest {
    project_id: String,
    job_id: String,
    #[serde(default)]
    repository_ids: Option<Vec<String>>,
    state: Value,
}

fn bad_request(code: &'static str, message: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, code, message.into())
}

fn validate_path(project_id: &str, job_id: &str) -> Result<(), ApiError> {
    if project_id.is_empty()
        || project_id.len() > 64
        || project_id.contains(':')
        || job_id.is_empty()
        || job_id.len() > 128
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_ENQUEUE",
            "Invalid index job enqueue request",
        ));
    }
    Ok(())
}

fn receipt(
    project_id: &str,
    job_id: &str,
    repository_ids: Value,
    state: Value,
    created_order: i64,
) -> Json<Value> {
    Json(json!({
        "projectId": project_id,
        "jobId": job_id,
        "repositoryIds": repository_ids,
        "state": state,
        "createdOrder": created_order.to_string(),
    }))
}

pub(super) async fn enqueue(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<EnqueueRequest>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    validate_path(&project_id, &request.job_id)?;
    if request.project_id != project_id
        || !super::index_job_shadow::is_valid_queued_snapshot(
            &request.state,
            &project_id,
            &request.job_id,
        )
        || request
            .repository_ids
            .as_ref()
            .is_some_and(|ids| ids.len() > 8192 || ids.iter().any(|id| id.len() > 1024))
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_ENQUEUE",
            "Invalid index job enqueue request",
        ));
    }
    let started_at = request
        .state
        .get("startedAt")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            bad_request(
                "INVALID_INDEX_JOB_ENQUEUE",
                "Invalid index job enqueue request",
            )
        })?;
    let repository_ids = request
        .repository_ids
        .as_ref()
        .map(|ids| Value::Array(ids.iter().cloned().map(Value::String).collect()))
        .unwrap_or(Value::Null);
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_QUEUE_UNAVAILABLE",
            "AI index job queue storage is unavailable".into(),
        )
    })?;
    let inserted = writer
        .query_opt(
            "INSERT INTO public.enterprise_ai_index_job_queue (project_id, job_id, repository_ids, job_state, started_at, status) VALUES ($1, $2, $3, $4, $5::text::timestamptz, 'queued') ON CONFLICT (project_id, job_id) DO NOTHING RETURNING created_order",
            &[
                &request.project_id,
                &request.job_id,
                &repository_ids,
                &request.state,
                &started_at,
            ],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INDEX_JOB_QUEUE_FAILED",
                "Unable to enqueue AI index job".into(),
            )
        })?;

    let created_order = if let Some(row) = inserted {
        row.get::<_, i64>(0)
    } else {
        let existing = writer
            .query_opt(
                "SELECT created_order, repository_ids = $3, job_state = $4 FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2",
                &[
                    &request.project_id,
                    &request.job_id,
                    &repository_ids,
                    &request.state,
                ],
            )
            .await
            .map_err(|_| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INDEX_JOB_QUEUE_FAILED",
                    "Unable to verify AI index job enqueue".into(),
                )
            })?;
        let Some(row) = existing else {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "INDEX_JOB_IDEMPOTENCY_CONFLICT",
                "AI index job id is already in use".into(),
            ));
        };
        if !row.get::<_, bool>(1) || !row.get::<_, bool>(2) {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "INDEX_JOB_IDEMPOTENCY_CONFLICT",
                "AI index job id is already in use".into(),
            ));
        }
        row.get::<_, i64>(0)
    };

    Ok(receipt(
        &project_id,
        &request.job_id,
        repository_ids,
        request.state,
        created_order,
    ))
}

pub(super) async fn get_enqueued(
    State(state): State<AppState>,
    Path((project_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    validate_path(&project_id, &job_id)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_QUEUE_UNAVAILABLE",
            "AI index job queue storage is unavailable".into(),
        )
    })?;
    let row = writer
        .query_opt(
            "SELECT repository_ids, job_state, created_order FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2",
            &[&project_id, &job_id],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INDEX_JOB_QUEUE_FAILED",
                "Unable to read AI index job enqueue".into(),
            )
        })?;
    let Some(row) = row else {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "INDEX_JOB_NOT_FOUND",
            "AI index job was not found".into(),
        ));
    };
    Ok(receipt(
        &project_id,
        &job_id,
        row.get(0),
        row.get(1),
        row.get(2),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct LeaseRequest {
    worker_id: String,
    claim_id: String,
    lease_seconds: u32,
    fence: Option<String>,
}

fn valid_lease_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

pub(super) fn leases_enabled(value: Option<&str>) -> bool {
    value == Some("true")
}

fn require_leases_enabled(enabled: bool) -> Result<(), ApiError> {
    if enabled {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_LEASES_DISABLED",
            "AI index job leases are disabled".into(),
        ))
    }
}

async fn lease_operation(
    state: AppState,
    project_id: String,
    job_id: String,
    headers: HeaderMap,
    request: LeaseRequest,
    operation: &str,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    require_leases_enabled(state.index_job_leases_enabled)?;
    validate_path(&project_id, &job_id)?;
    if !valid_lease_id(&request.worker_id)
        || !valid_lease_id(&request.claim_id)
        || !(1..=300).contains(&request.lease_seconds)
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_LEASE",
            "Invalid index job lease request",
        ));
    }
    let fence = match (&request.fence, operation) {
        (None, "claim") => 0,
        (Some(value), "renew" | "release") => value
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| {
                bad_request("INVALID_INDEX_JOB_LEASE", "Invalid index job lease request")
            })?,
        _ => {
            return Err(bad_request(
                "INVALID_INDEX_JOB_LEASE",
                "Invalid index job lease request",
            ));
        }
    };
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_QUEUE_UNAVAILABLE",
            "AI index job queue storage is unavailable".into(),
        )
    })?;
    let sql = match operation {
        "claim" => {
            "UPDATE public.enterprise_ai_index_job_queue SET status = 'running', lease_owner = $3, lease_claim_id = $4, lease_expires_at = clock_timestamp() + $5::integer * interval '1 second', fencing_token = fencing_token + 1, attempt_count = attempt_count + 1 WHERE project_id = $1 AND job_id = $2 AND execution_mode = 'managed' AND (status = 'queued' OR (status = 'running' AND lease_expires_at <= clock_timestamp())) RETURNING fencing_token, attempt_count, lease_expires_at::text"
        }
        "renew" => {
            "UPDATE public.enterprise_ai_index_job_queue SET lease_expires_at = GREATEST(lease_expires_at, clock_timestamp() + $5::integer * interval '1 second') WHERE project_id = $1 AND job_id = $2 AND lease_owner = $3 AND lease_claim_id = $4 AND fencing_token = $6 AND lease_expires_at > clock_timestamp() RETURNING fencing_token, attempt_count, lease_expires_at::text"
        }
        _ => {
            "UPDATE public.enterprise_ai_index_job_queue SET status = 'queued', lease_owner = NULL, lease_claim_id = NULL, lease_expires_at = NULL WHERE project_id = $1 AND job_id = $2 AND lease_owner = $3 AND lease_claim_id = $4 AND fencing_token = $6 AND lease_expires_at > clock_timestamp() AND $5::integer > 0 RETURNING fencing_token, attempt_count, NULL::text"
        }
    };
    let seconds = request.lease_seconds as i32;
    let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = if operation == "claim" {
        &[
            &project_id,
            &job_id,
            &request.worker_id,
            &request.claim_id,
            &seconds,
        ]
    } else {
        &[
            &project_id,
            &job_id,
            &request.worker_id,
            &request.claim_id,
            &seconds,
            &fence,
        ]
    };
    let mut row = writer.query_opt(sql, params).await.map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INDEX_JOB_QUEUE_FAILED",
            "Unable to update AI index job lease".into(),
        )
    })?;
    if row.is_none() && operation == "claim" {
        row = writer.query_opt("SELECT fencing_token, attempt_count, lease_expires_at::text FROM public.enterprise_ai_index_job_queue WHERE project_id = $1 AND job_id = $2 AND execution_mode = 'managed' AND lease_owner = $3 AND lease_claim_id = $4 AND lease_expires_at > clock_timestamp()", &[&project_id, &job_id, &request.worker_id, &request.claim_id]).await.map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INDEX_JOB_QUEUE_FAILED", "Unable to read AI index job lease".into()))?;
    }
    let row = row.ok_or_else(|| {
        ApiError(
            StatusCode::CONFLICT,
            "INDEX_JOB_LEASE_CONFLICT",
            "AI index job lease is unavailable or stale".into(),
        )
    })?;
    Ok(Json(
        json!({"projectId": project_id, "jobId": job_id, "workerId": request.worker_id, "claimId": request.claim_id, "fence": row.get::<_, i64>(0).to_string(), "attemptCount": row.get::<_, i64>(1).to_string(), "expiresAt": row.get::<_, Option<String>>(2)}),
    ))
}

pub(super) async fn claim(
    State(state): State<AppState>,
    Path((project_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<LeaseRequest>,
) -> Result<Json<Value>, ApiError> {
    lease_operation(state, project_id, job_id, headers, request, "claim").await
}
pub(super) async fn renew(
    State(state): State<AppState>,
    Path((project_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<LeaseRequest>,
) -> Result<Json<Value>, ApiError> {
    lease_operation(state, project_id, job_id, headers, request, "renew").await
}
pub(super) async fn release(
    State(state): State<AppState>,
    Path((project_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<LeaseRequest>,
) -> Result<Json<Value>, ApiError> {
    lease_operation(state, project_id, job_id, headers, request, "release").await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TerminalRequest {
    worker_id: String,
    claim_id: String,
    fence: String,
    status: TerminalStatus,
    state: Value,
    catalog: Option<TerminalCatalog>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum TerminalStatus {
    Completed,
    Failed,
}

impl TerminalStatus {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalCatalog {
    summary: String,
    full: String,
}

fn invalid_terminal() -> ApiError {
    bad_request(
        "INVALID_INDEX_JOB_TERMINAL",
        "Invalid terminal index job input",
    )
}

fn require_terminal_enabled(enabled: bool) -> Result<(), ApiError> {
    if enabled {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_TERMINAL_DISABLED",
            "AI index job finalization is disabled".into(),
        ))
    }
}

fn terminal_repository_ids(request: &TerminalRequest) -> Result<Option<Value>, ApiError> {
    match (&request.status, &request.catalog) {
        (TerminalStatus::Failed, None) => Ok(None),
        (TerminalStatus::Completed, Some(catalog)) => {
            let summary = index_catalog::validate_catalog("summary", &catalog.summary)?;
            let full = index_catalog::validate_catalog("full", &catalog.full)?;
            let chunks = full["chunks"].as_array().ok_or_else(invalid_terminal)?;
            if summary["generatedAt"] != full["generatedAt"]
                || summary["repositoryIds"] != full["repositoryIds"]
                || summary["chunkCount"].as_u64() != u64::try_from(chunks.len()).ok()
                || summary["chunkCount"] != request.state["catalogChunks"]
            {
                return Err(invalid_terminal());
            }
            Ok(Some(summary["repositoryIds"].clone()))
        }
        _ => Err(invalid_terminal()),
    }
}

fn valid_terminal_timestamp(value: &Value) -> bool {
    let Some(raw) = value.as_str() else {
        return false;
    };
    let b = raw.as_bytes();
    if b.len() != 24
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
        || b[19] != b'.'
        || b[23] != b'Z'
    {
        return false;
    }
    let decimal = |digits: &[u8]| {
        digits.iter().try_fold(0_u32, |acc, digit| {
            digit
                .is_ascii_digit()
                .then(|| acc * 10 + u32::from(*digit - b'0'))
        })
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second), Some(_)) = (
        decimal(&b[0..4]),
        decimal(&b[5..7]),
        decimal(&b[8..10]),
        decimal(&b[11..13]),
        decimal(&b[14..16]),
        decimal(&b[17..19]),
        decimal(&b[20..23]),
    ) else {
        return false;
    };
    let days = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    year > 0 && (1..=days).contains(&day) && hour < 24 && minute < 60 && second < 60
}

fn terminal_snapshot_bytes(
    project_id: &str,
    job_id: &str,
    request: &mut TerminalRequest,
) -> Result<Vec<u8>, ApiError> {
    let state = &mut request.state;
    let status = request.status.as_str();
    super::index_job_shadow::validate_job(state, project_id, job_id)
        .map_err(|_| invalid_terminal())?;
    if state["status"] != status
        || state["progress"]["phase"] != status
        || !valid_terminal_timestamp(&state["startedAt"])
        || !valid_terminal_timestamp(&state["finishedAt"])
        || state["catalogChunks"]
            .as_u64()
            .is_none_or(|count| count > 9_007_199_254_740_991)
        || (matches!(request.status, TerminalStatus::Completed)
            && state["progress"]["current"].as_f64() != state["progress"]["total"].as_f64())
    {
        return Err(invalid_terminal());
    }
    state.sort_all_objects();
    let bytes = serde_json::to_vec(state).map_err(|_| invalid_terminal())?;
    if bytes.len() > MAX_TERMINAL_SNAPSHOT_BYTES {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INDEX_JOB_TERMINAL_STATE_TOO_LARGE",
            "Terminal snapshot exceeds the size limit".into(),
        ));
    }
    Ok(bytes)
}

fn terminal_digest(
    project_id: &str,
    job_id: &str,
    fence: i64,
    request: &TerminalRequest,
    state: &[u8],
) -> ring::digest::Digest {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(b"veriqorn/index-job-terminal/v2\0");
    let mut add = |field: &[u8]| {
        digest.update(&(field.len() as u64).to_be_bytes());
        digest.update(field);
    };
    add(project_id.as_bytes());
    add(job_id.as_bytes());
    add(request.worker_id.as_bytes());
    add(request.claim_id.as_bytes());
    add(&fence.to_be_bytes());
    add(request.status.as_str().as_bytes());
    add(state);
    if let Some(catalog) = &request.catalog {
        add(catalog.summary.as_bytes());
        add(catalog.full.as_bytes());
    }
    digest.finish()
}

fn terminal_database_error(error: tokio_postgres::Error) -> ApiError {
    match error.code().map(tokio_postgres::error::SqlState::code) {
        Some("P5100") => invalid_terminal(),
        Some("P5101") => ApiError(
            StatusCode::CONFLICT,
            "INDEX_JOB_LEASE_CONFLICT",
            "AI index job lease is unavailable or stale".into(),
        ),
        Some("P5102") => ApiError(
            StatusCode::CONFLICT,
            "INDEX_JOB_TERMINAL_CONFLICT",
            "AI index job already has a different terminal receipt".into(),
        ),
        _ => ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INDEX_JOB_TERMINAL_FAILED",
            "Unable to store or read AI index job terminal receipt".into(),
        ),
    }
}

fn terminal_writer(state: &AppState) -> Result<&tokio_postgres::Client, ApiError> {
    state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_QUEUE_UNAVAILABLE",
            "AI index job queue storage is unavailable".into(),
        )
    })
}

pub(super) async fn finalize(
    State(state): State<AppState>,
    Path((project_id, job_id)): Path<(String, String)>,
    request: Request,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, request.headers())?;
    require_terminal_enabled(state.index_job_terminal_enabled)?;
    validate_path(&project_id, &job_id)?;
    let Json(mut request) = Json::<TerminalRequest>::from_request(request, &state)
        .await
        .map_err(|error| {
            ApiError(
                error.status(),
                "INVALID_INDEX_JOB_TERMINAL",
                "Invalid terminal index job request body".into(),
            )
        })?;
    if !valid_lease_id(&request.worker_id) || !valid_lease_id(&request.claim_id) {
        return Err(invalid_terminal());
    }
    let fence = request
        .fence
        .parse::<i64>()
        .ok()
        .filter(|number| *number > 0 && request.fence == number.to_string())
        .ok_or_else(invalid_terminal)?;
    let snapshot = terminal_snapshot_bytes(&project_id, &job_id, &mut request)?;
    let repository_ids = terminal_repository_ids(&request)?;
    let summary_key = index_catalog::catalog_setting_key(&project_id, "summary");
    let full_key = index_catalog::catalog_setting_key(&project_id, "full");
    let summary = request
        .catalog
        .as_ref()
        .map(|catalog| catalog.summary.as_str());
    let full = request
        .catalog
        .as_ref()
        .map(|catalog| catalog.full.as_str());
    let digest = terminal_digest(&project_id, &job_id, fence, &request, &snapshot);
    let row = terminal_writer(&state)?.query_one(
        "SELECT public.finish_enterprise_ai_index_job($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        &[&project_id, &job_id, &request.worker_id, &request.claim_id, &fence,
          &request.status.as_str(), &digest.as_ref(), &summary_key, &summary,
          &full_key, &full, &repository_ids, &request.state],
    ).await.map_err(terminal_database_error)?;
    let mut receipt: Value = row.get(0);
    receipt["requestDigest"] = json!(
        digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    Ok(Json(receipt))
}

pub(super) async fn get_terminal(
    State(state): State<AppState>,
    Path((project_id, job_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    require_terminal_enabled(state.index_job_terminal_enabled)?;
    validate_path(&project_id, &job_id)?;
    let row = terminal_writer(&state)?.query_opt(
        "SELECT receipt, request_digest FROM public.enterprise_ai_index_job_terminal_receipt WHERE project_id = $1 AND job_id = $2",
        &[&project_id, &job_id],
    ).await.map_err(terminal_database_error)?;
    row.map(|row| {
        let mut receipt: Value = row.get(0);
        let digest: Vec<u8> = row.get(1);
        receipt["requestDigest"] = json!(
            digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        Json(receipt)
    })
    .ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "INDEX_JOB_TERMINAL_NOT_FOUND",
            "AI index job terminal receipt was not found".into(),
        )
    })
}

#[cfg(test)]
mod lease_tests {
    use super::*;

    #[test]
    fn leases_are_disabled_unless_explicitly_enabled() {
        assert!(!leases_enabled(None));
        assert!(!leases_enabled(Some("false")));
        assert!(!leases_enabled(Some("TRUE")));
        assert!(leases_enabled(Some("true")));
        let error = require_leases_enabled(leases_enabled(None)).err().unwrap();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.1, "INDEX_JOB_LEASES_DISABLED");
        assert!(require_leases_enabled(true).is_ok());
    }
}
