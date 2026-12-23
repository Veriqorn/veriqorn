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
