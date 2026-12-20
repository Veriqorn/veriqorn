use super::{ApiError, AppState};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) async fn latest_failure_analysis(
    State(state): State<AppState>,
    Path((project, requested_run_id, result_id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let run_id = super::run_results::authenticate_read(&state, &headers, &requested_run_id)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let row = state.db.query_opt(r#"
        SELECT row_to_json(analysis) FROM (
            SELECT stored.id, stored."testResultId", stored."allureId", stored."testRunId", stored.summary,
                   stored."likelyRootCauses", stored.confidence, stored.evidence, stored.warnings, stored.model, stored."generatedAt"
            FROM public.ai_analysis_result AS stored
            JOIN public.test_result AS result ON result.id = $3::text::uuid
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE stored."testResultId" = $3 AND run.id = $1 AND run."projectId" = $2
            ORDER BY stored.id DESC LIMIT 1
        ) AS analysis
    "#, &[&run_id, &project, &result_id]).await.map_err(|_| ApiError(
        StatusCode::SERVICE_UNAVAILABLE, "AI_READ_UNAVAILABLE", "Unable to read stored failure analysis".into(),
    ))?;
    let analysis = row.map_or(Value::Null, |row| row.get::<_, Value>(0));
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "resultId": result_id, "analysis": analysis}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredFailureAnalysis {
    allure_id: Option<String>,
    summary: String,
    likely_root_causes: Vec<String>,
    confidence: f64,
    evidence: Vec<Value>,
    warnings: Vec<String>,
    model: String,
}

pub(super) async fn save_failure_analysis(
    State(state): State<AppState>,
    Path((project, requested_run_id, result_id)): Path<(String, String, String)>,
    headers: HeaderMap,
    Json(input): Json<StoredFailureAnalysis>,
) -> Result<Json<Value>, ApiError> {
    let run_id = super::run_results::authenticate_read(&state, &headers, &requested_run_id)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_WRITES_DISABLED",
            "Rust writes are disabled".into(),
        )
    })?;
    let causes = json!(input.likely_root_causes);
    let evidence = json!(input.evidence);
    let warnings = json!(input.warnings);
    let row = writer.query_opt(r#"
        INSERT INTO public.ai_analysis_result ("testResultId", "allureId", "testRunId", summary,
                                                "likelyRootCauses", confidence, evidence, warnings, model)
        SELECT $3, $4, run.id, $5, $6, $7, $8, $9, $10
        FROM public.test_result AS result JOIN public.test_run AS run ON run.id = result."testRunId"
        WHERE result.id = $3::varchar::uuid AND run.id = $1 AND run."projectId" = $2
        RETURNING id
    "#, &[&run_id, &project, &result_id, &input.allure_id, &input.summary, &causes, &input.confidence,
          &evidence, &warnings, &input.model,
    ]).await.map_err(|_| ApiError(
        StatusCode::INTERNAL_SERVER_ERROR, "AI_WRITE_FAILED", "Unable to store failure analysis".into(),
    ))?.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "TEST_RESULT_NOT_FOUND", "Test result not found".into()))?;
    let id: i32 = row.get(0);
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "resultId": result_id, "id": id}),
    ))
}
