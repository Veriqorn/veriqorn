use super::{ApiError, AppState};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::GenericClient;

/// The newest stored analysis of a test result. Runs without a project belong
/// to `default`.
pub(crate) async fn latest(
    db: &impl GenericClient,
    project: &str,
    run_id: i32,
    result_id: &str,
) -> Result<Option<Value>, tokio_postgres::Error> {
    let row = db.query_opt(r#"
        SELECT row_to_json(analysis) FROM (
            SELECT stored.id, stored."testResultId", stored."allureId", stored."testRunId", stored.summary,
                   stored."likelyRootCauses", stored.confidence, stored.evidence, stored.warnings, stored.model, stored."generatedAt"
            FROM public.ai_analysis_result AS stored
            JOIN public.test_result AS result ON result.id = $3::text::uuid
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE stored."testResultId" = $3 AND run.id = $1 AND coalesce(run."projectId", 'default') = $2
            ORDER BY stored.id DESC LIMIT 1
        ) AS analysis
    "#, &[&run_id, &project, &result_id]).await?;
    Ok(row.map(|row| row.get(0)))
}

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
    let analysis = latest(state.db.as_ref(), &project, run_id, &result_id)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "AI_READ_UNAVAILABLE",
                "Unable to read stored failure analysis".into(),
            )
        })?;
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "resultId": result_id, "analysis": analysis}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredFailureAnalysis {
    pub(crate) allure_id: Option<String>,
    pub(crate) summary: String,
    pub(crate) likely_root_causes: Vec<String>,
    pub(crate) confidence: f64,
    pub(crate) evidence: Vec<Value>,
    pub(crate) warnings: Vec<String>,
    pub(crate) model: String,
}

/// Stores an analysis. Returns its id, or `None` when the result is not in this
/// run and project.
pub(crate) async fn store(
    db: &impl GenericClient,
    project: &str,
    run_id: i32,
    result_id: &str,
    input: &StoredFailureAnalysis,
) -> Result<Option<i32>, tokio_postgres::Error> {
    let causes = json!(input.likely_root_causes);
    let evidence = json!(input.evidence);
    let warnings = json!(input.warnings);
    let row = db.query_opt(r#"
        INSERT INTO public.ai_analysis_result ("testResultId", "allureId", "testRunId", summary,
                                                "likelyRootCauses", confidence, evidence, warnings, model)
        SELECT $3, $4, run.id, $5, $6, $7, $8, $9, $10
        FROM public.test_result AS result JOIN public.test_run AS run ON run.id = result."testRunId"
        WHERE result.id = $3::varchar::uuid AND run.id = $1 AND coalesce(run."projectId", 'default') = $2
        RETURNING id
    "#, &[&run_id, &project, &result_id, &input.allure_id, &input.summary, &causes, &input.confidence,
          &evidence, &warnings, &input.model,
    ]).await?;
    Ok(row.map(|row| row.get(0)))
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
    let id = store(writer.as_ref(), &project, run_id, &result_id, &input)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "AI_WRITE_FAILED",
                "Unable to store failure analysis".into(),
            )
        })?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "TEST_RESULT_NOT_FOUND",
                "Test result not found".into(),
            )
        })?;
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "resultId": result_id, "id": id}),
    ))
}
