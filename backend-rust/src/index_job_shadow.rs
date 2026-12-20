use crate::{ApiError, AppState, ComputeState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const MAX_IDENTIFIER_BYTES: usize = 128;
const MAX_PROGRESS_TEXT_BYTES: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TransitionRequest {
    project_id: String,
    job_id: String,
    sequence: u64,
    before: Value,
    event: Value,
    #[serde(default)]
    expected_after: Option<Value>,
}

fn bad_request(code: &'static str, message: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, code, message.into())
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty() && project_id.len() <= 64 && !project_id.contains(':')
}

fn string_field<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str, ApiError> {
    object.get(key).and_then(Value::as_str).ok_or_else(|| {
        bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        )
    })
}

pub(super) fn validate_job(value: &Value, project_id: &str, job_id: &str) -> Result<(), ApiError> {
    let object = value.as_object().ok_or_else(|| {
        bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        )
    })?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "catalogChunks"
                | "finishedAt"
                | "id"
                | "message"
                | "progress"
                | "projectId"
                | "startedAt"
                | "status"
        )
    }) || string_field(object, "startedAt")?.is_empty()
        || string_field(object, "startedAt")?.len() > 64
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    if string_field(object, "projectId")? != project_id || string_field(object, "id")? != job_id {
        return Err(bad_request(
            "INDEX_JOB_MISMATCH",
            "Index job does not match request",
        ));
    }
    if !matches!(
        string_field(object, "status")?,
        "queued" | "running" | "completed" | "failed"
    ) {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    if object
        .get("catalogChunks")
        .and_then(Value::as_u64)
        .is_none()
        || object.get("finishedAt").is_some_and(|value| {
            value
                .as_str()
                .is_none_or(|text| text.is_empty() || text.len() > 64)
        })
        || object
            .get("message")
            .is_some_and(|value| value.as_str().is_none_or(|text| text.len() > 1024))
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    let progress = object
        .get("progress")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            bad_request(
                "INVALID_INDEX_JOB_TRANSITION",
                "Invalid index job transition",
            )
        })?;
    if progress.keys().any(|key| {
        !matches!(
            key.as_str(),
            "current" | "currentFile" | "currentRepository" | "phase" | "total"
        )
    }) || ["current", "total"].iter().any(|key| {
        progress
            .get(*key)
            .and_then(Value::as_f64)
            .is_none_or(|number| !number.is_finite() || number < 0.0)
    }) || ["currentFile", "currentRepository"].iter().any(|key| {
        progress.get(*key).is_some_and(|value| {
            value
                .as_str()
                .is_none_or(|text| text.len() > MAX_PROGRESS_TEXT_BYTES)
        })
    }) {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    if !matches!(
        string_field(progress, "phase")?,
        "queued" | "preparing" | "scanning" | "chunking" | "persisting" | "completed" | "failed"
    ) || !progress.get("current").is_some_and(Value::is_number)
        || !progress.get("total").is_some_and(Value::is_number)
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    Ok(())
}

pub(super) fn is_valid_queued_snapshot(value: &Value, project_id: &str, job_id: &str) -> bool {
    if !valid_project_id(project_id) || validate_job(value, project_id, job_id).is_err() {
        return false;
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(progress) = object.get("progress").and_then(Value::as_object) else {
        return false;
    };
    object.get("status").and_then(Value::as_str) == Some("queued")
        && progress.get("phase").and_then(Value::as_str) == Some("queued")
        && progress.get("current").and_then(Value::as_f64) == Some(0.0)
        && progress.get("total").and_then(Value::as_f64) == Some(0.0)
}

fn apply_progress_patch(
    progress: &mut Map<String, Value>,
    patch: &Map<String, Value>,
) -> Result<(), ApiError> {
    for key in patch.keys() {
        if !matches!(
            key.as_str(),
            "current" | "currentFile" | "currentRepository" | "phase" | "total"
        ) {
            return Err(bad_request(
                "INVALID_INDEX_JOB_TRANSITION",
                "Invalid index job transition",
            ));
        }
    }
    for key in ["current", "total"] {
        if let Some(value) = patch.get(key) {
            let number = value
                .as_f64()
                .filter(|number| number.is_finite())
                .ok_or_else(|| {
                    bad_request(
                        "INVALID_INDEX_JOB_TRANSITION",
                        "Invalid index job transition",
                    )
                })?;
            progress.insert(key.into(), json!(number.max(0.0)));
        }
    }
    if let Some(value) = patch.get("phase") {
        if !matches!(
            value.as_str(),
            Some(
                "queued"
                    | "preparing"
                    | "scanning"
                    | "chunking"
                    | "persisting"
                    | "completed"
                    | "failed"
            )
        ) {
            return Err(bad_request(
                "INVALID_INDEX_JOB_TRANSITION",
                "Invalid index job transition",
            ));
        }
        progress.insert("phase".into(), value.clone());
    }
    for key in ["currentFile", "currentRepository"] {
        if let Some(value) = patch.get(key) {
            if value
                .as_str()
                .is_none_or(|text| text.len() > MAX_PROGRESS_TEXT_BYTES)
            {
                return Err(bad_request(
                    "INVALID_INDEX_JOB_TRANSITION",
                    "Invalid index job transition",
                ));
            }
            progress.insert(key.into(), value.clone());
        }
    }
    Ok(())
}

fn apply_event(before: &Value, event: &Value) -> Result<Value, ApiError> {
    let mut after = before.clone();
    let after_object = after.as_object_mut().ok_or_else(|| {
        bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        )
    })?;
    let event = event.as_object().ok_or_else(|| {
        bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        )
    })?;
    if event
        .keys()
        .any(|key| !matches!(key.as_str(), "fields" | "progressPatch"))
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    if let Some(fields) = event.get("fields") {
        let fields = fields.as_object().ok_or_else(|| {
            bad_request(
                "INVALID_INDEX_JOB_TRANSITION",
                "Invalid index job transition",
            )
        })?;
        for (key, value) in fields {
            let valid = match key.as_str() {
                "status" => matches!(
                    value.as_str(),
                    Some("queued" | "running" | "completed" | "failed")
                ),
                "finishedAt" => value
                    .as_str()
                    .is_some_and(|text| !text.is_empty() && text.len() <= 64),
                "message" => value.as_str().is_some_and(|text| text.len() <= 1024),
                "catalogChunks" => value.as_u64().is_some(),
                _ => false,
            };
            if !valid {
                return Err(bad_request(
                    "INVALID_INDEX_JOB_TRANSITION",
                    "Invalid index job transition",
                ));
            }
            after_object.insert(key.clone(), value.clone());
        }
    }
    if let Some(patch) = event.get("progressPatch") {
        let patch = patch.as_object().ok_or_else(|| {
            bad_request(
                "INVALID_INDEX_JOB_TRANSITION",
                "Invalid index job transition",
            )
        })?;
        let progress = after_object
            .get_mut("progress")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| {
                bad_request(
                    "INVALID_INDEX_JOB_TRANSITION",
                    "Invalid index job transition",
                )
            })?;
        apply_progress_patch(progress, patch)?;
    }
    Ok(after)
}

fn calculate_transition(project_id: &str, request: &TransitionRequest) -> Result<Value, ApiError> {
    if !valid_project_id(project_id)
        || request.project_id != project_id
        || request.job_id.is_empty()
        || request.job_id.len() > MAX_IDENTIFIER_BYTES
        || (request.sequence == 0 && request.event != json!({}))
    {
        return Err(bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        ));
    }
    validate_job(&request.before, project_id, &request.job_id)?;
    let after = apply_event(&request.before, &request.event)?;
    validate_job(&after, project_id, &request.job_id)?;
    Ok(after)
}

fn expected_after_matches(actual: &Value, expected: &Value) -> bool {
    let mut actual = actual.clone();
    let mut expected = expected.clone();
    let (Some(actual_progress), Some(expected_progress)) = (
        actual.get_mut("progress").and_then(Value::as_object_mut),
        expected.get_mut("progress").and_then(Value::as_object_mut),
    ) else {
        return false;
    };
    for key in ["current", "total"] {
        let (Some(actual_number), Some(expected_number)) = (
            actual_progress.get(key).and_then(Value::as_f64),
            expected_progress.get(key).and_then(Value::as_f64),
        ) else {
            return false;
        };
        if actual_number != expected_number {
            return false;
        }
        actual_progress.remove(key);
        expected_progress.remove(key);
    }
    actual == expected
}

fn transition_receipt(project_id: &str, request: &TransitionRequest, after: Value) -> Json<Value> {
    Json(json!({
        "projectId": project_id,
        "jobId": request.job_id,
        "sequence": request.sequence,
        "after": after,
    }))
}

pub(super) async fn reduce_transition(
    State(state): State<ComputeState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<TransitionRequest>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let after = calculate_transition(&project_id, &request)?;
    Ok(transition_receipt(&project_id, &request, after))
}

pub(super) async fn persist_transition(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<TransitionRequest>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let after = calculate_transition(&project_id, &request)?;
    let expected_after = request.expected_after.as_ref().ok_or_else(|| {
        bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Expected index job snapshot is required",
        )
    })?;
    validate_job(expected_after, &project_id, &request.job_id)?;
    if !expected_after_matches(&after, expected_after) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "INDEX_JOB_TRANSITION_MISMATCH",
            "Rust and Enterprise index job snapshots differ".into(),
        ));
    }
    let sequence = i64::try_from(request.sequence).map_err(|_| {
        bad_request(
            "INVALID_INDEX_JOB_TRANSITION",
            "Invalid index job transition",
        )
    })?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_JOB_STORE_UNAVAILABLE",
            "Index job state storage is unavailable".into(),
        )
    })?;

    let inserted = if sequence == 0 {
        writer
            .query_opt(
                "INSERT INTO public.enterprise_ai_index_job_shadow_state (project_id, job_id, sequence, initial_state, before_state, event, after_state) VALUES ($1, $2, 0, $3, $3, '{}'::jsonb, $3) ON CONFLICT (project_id, job_id) DO UPDATE SET initial_state = EXCLUDED.initial_state WHERE enterprise_ai_index_job_shadow_state.initial_state IS NULL RETURNING sequence",
                &[&request.project_id, &request.job_id, &request.before],
            )
            .await
    } else {
        writer
            .query_opt(
                "INSERT INTO public.enterprise_ai_index_job_shadow_state (project_id, job_id, sequence, initial_state, before_state, event, after_state) VALUES ($1, $2, $3, NULL::jsonb, $4, $5, $6) ON CONFLICT (project_id, job_id) DO UPDATE SET sequence = EXCLUDED.sequence, before_state = EXCLUDED.before_state, event = EXCLUDED.event, after_state = EXCLUDED.after_state, updated_at = CURRENT_TIMESTAMP WHERE enterprise_ai_index_job_shadow_state.sequence < EXCLUDED.sequence RETURNING sequence",
                &[
                    &request.project_id,
                    &request.job_id,
                    &sequence,
                    &request.before,
                    &request.event,
                    &after,
                ],
            )
            .await
    }
    .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INDEX_JOB_STORE_FAILED",
                "Unable to persist index job state".into(),
            )
        })?;

    if inserted.is_none() {
        let existing = writer
            .query_opt(
                "SELECT sequence, initial_state IS NOT DISTINCT FROM $3, before_state = $4, event = $5, after_state = $6 FROM public.enterprise_ai_index_job_shadow_state WHERE project_id = $1 AND job_id = $2",
                &[
                    &request.project_id,
                    &request.job_id,
                    &request.before,
                    &request.before,
                    &request.event,
                    &after,
                ],
            )
            .await
            .map_err(|_| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INDEX_JOB_STORE_FAILED",
                    "Unable to verify persisted index job state".into(),
                )
            })?;
        let idempotent = existing.is_some_and(|row| {
            if sequence == 0 {
                row.get::<_, bool>(1) && row.get::<_, i64>(0) >= 0
            } else {
                row.get::<_, i64>(0) == sequence
                    && row.get::<_, bool>(2)
                    && row.get::<_, bool>(3)
                    && row.get::<_, bool>(4)
            }
        });
        if !idempotent {
            return Err(ApiError(
                StatusCode::CONFLICT,
                "INDEX_JOB_SEQUENCE_CONFLICT",
                "Index job state sequence is stale or conflicting".into(),
            ));
        }
    }

    Ok(transition_receipt(&project_id, &request, after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::{Request, header},
        routing::post,
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    fn base_job() -> Value {
        json!({
            "id": "job-a",
            "projectId": "project-a",
            "status": "running",
            "startedAt": "2026-12-19T10:00:00.000Z",
            "catalogChunks": 0,
            "progress": {
                "current": 2,
                "currentFile": "src/a.ts",
                "currentRepository": "repo-a",
                "phase": "chunking",
                "total": 4
            }
        })
    }

    #[test]
    fn reduces_progress_and_preserves_unspecified_fields() {
        let after = apply_event(
            &base_job(),
            &json!({"progressPatch":{"current":-1,"phase":"persisting","total":8}}),
        )
        .unwrap_or_else(|_| panic!("valid progress patch must reduce"));
        assert_eq!(after["progress"]["current"].as_f64(), Some(0.0));
        assert_eq!(after["progress"]["total"].as_f64(), Some(8.0));
        assert_eq!(after["progress"]["phase"], "persisting");
        assert_eq!(after["progress"]["currentFile"], "src/a.ts");
        assert_eq!(after["progress"]["currentRepository"], "repo-a");
    }

    #[test]
    fn applies_terminal_fields_and_completed_progress() {
        let after = apply_event(
            &base_job(),
            &json!({
                "fields":{"status":"completed","finishedAt":"2026-12-19T10:01:00.000Z","catalogChunks":12},
                "progressPatch":{"current":4,"phase":"completed","total":4}
            }),
        )
        .unwrap_or_else(|_| panic!("valid completion patch must reduce"));
        assert_eq!(after["status"], "completed");
        assert_eq!(after["finishedAt"], "2026-12-19T10:01:00.000Z");
        assert_eq!(after["catalogChunks"], 12);
        assert_eq!(after["progress"]["currentFile"], "src/a.ts");
    }

    #[test]
    fn rejects_unapproved_fields_and_invalid_values() {
        assert!(apply_event(&base_job(), &json!({"fields":{"projectId":"other"}})).is_err());
        assert!(apply_event(&base_job(), &json!({"progressPatch":{"phase":"unknown"}})).is_err());
        assert!(apply_event(&base_job(), &json!({"fields":{"message":null}})).is_err());
        let mut job_with_extra = base_job();
        job_with_extra["unapproved"] = json!("echo this");
        assert!(validate_job(&job_with_extra, "project-a", "job-a").is_err());
        let mut progress_with_extra = base_job();
        progress_with_extra["progress"]["unapproved"] = json!("echo this");
        assert!(validate_job(&progress_with_extra, "project-a", "job-a").is_err());
    }

    #[tokio::test]
    async fn route_checks_bearer_project_and_job_scope() {
        let app = Router::new()
            .route(
                "/internal/v1/projects/{project_id}/ai/index-job-transition",
                post(reduce_transition),
            )
            .with_state(ComputeState {
                token: Arc::from("secret"),
            });
        let request = |path: &str, auth: &str, project_id: &str| {
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, auth)
                .body(Body::from(
                    json!({
                        "projectId": project_id,
                        "jobId": "job-a",
                        "sequence": 1,
                        "before": base_job(),
                        "event": {"progressPatch":{"current":3}}
                    })
                    .to_string(),
                ))
                .unwrap()
        };
        let bad_auth = app
            .clone()
            .oneshot(request(
                "/internal/v1/projects/project-a/ai/index-job-transition",
                "Bearer wrong",
                "project-a",
            ))
            .await
            .unwrap();
        assert_eq!(bad_auth.status(), StatusCode::UNAUTHORIZED);
        let mismatch = app
            .clone()
            .oneshot(request(
                "/internal/v1/projects/project-a/ai/index-job-transition",
                "Bearer secret",
                "project-b",
            ))
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
        let ok = app
            .oneshot(request(
                "/internal/v1/projects/project-a/ai/index-job-transition",
                "Bearer secret",
                "project-a",
            ))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let receipt: Value =
            serde_json::from_slice(&to_bytes(ok.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        assert_eq!(receipt["projectId"], "project-a");
        assert_eq!(receipt["jobId"], "job-a");
        assert_eq!(receipt["sequence"], 1);
        assert_eq!(receipt["after"]["progress"]["current"].as_f64(), Some(3.0));
    }
}
