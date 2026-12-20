use super::{ApiError, AppState, constant_time_eq, parse_run_id};
use axum::{
    Json,
    extract::{Path, State},
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

const ATTACHMENTS: &str = r#"
SELECT ta.id::text AS id, ta.name, ta.type, ta.source, ta."stepId"::text AS "stepId"
FROM public.test_attachment ta
LEFT JOIN test_step ts ON ts.id = ta."stepId"
JOIN results tr ON tr.id = COALESCE(ta."testResultId", ts."testResultId")
"#;

const STEP_ATTACHMENTS: &str = r#"
SELECT tsa.id::text AS id, tsa.name, tsa.type, tsa.source, tsa."stepId"::text AS "stepId"
FROM public.test_step_attachment tsa
JOIN steps ts ON ts.id = tsa."stepId"
"#;

const SNAPSHOT_SQL: &str = r#"
WITH run AS (
    SELECT id FROM test_run
    WHERE id = $1 AND ("projectId" = $2 OR ($2 = 'default' AND "projectId" IS NULL))
), results AS (
    SELECT tr.* FROM test_result tr JOIN run ON run.id = tr."testRunId"
), steps AS (
    SELECT ts.id, ts.name, ts.status, ts.stage, ts."startTime", ts."endTime",
           ts."statusDetails", ts.parameters, ts."parentStepId", ts."testResultId"
    FROM test_step ts JOIN results tr ON tr.id = ts."testResultId"
), attachments AS (
    __ATTACHMENTS__
), history AS (
    SELECT tr.id::text AS id, tr.uuid::text AS uuid, tr.status, tr."startTime",
           tr."endTime", tr.duration, tr."testRunId"::text AS "testRunId", tr.name,
           row_number() OVER (PARTITION BY tr.name ORDER BY tr."startTime" DESC, tr.id DESC) AS ordinal
    FROM test_result tr JOIN test_run historical_run ON historical_run.id = tr."testRunId"
    WHERE historical_run."projectId" = $2
      AND tr.name IN (SELECT name FROM results WHERE name <> '')
)
SELECT json_build_object(
    'runId', run.id, 'projectId', $2::text,
    'results', COALESCE((SELECT json_agg(results ORDER BY "startTime" DESC, id DESC) FROM results), '[]'::json),
    'steps', COALESCE((SELECT json_agg(steps ORDER BY "startTime" ASC, id ASC) FROM steps), '[]'::json),
    'attachments', COALESCE((SELECT json_agg(attachments ORDER BY id ASC, name ASC, type ASC, source ASC, "stepId" ASC) FROM attachments), '[]'::json),
    -- to_jsonb() rebuilds the object and jsonb reorders keys by length and then
    -- bytewise, which changed the key order of every history entry compared with
    -- the Bun path. json_build_object keeps the order written here, and `name`
    -- stays last because the caller removes it and keeps the remaining order.
    'history', COALESCE((SELECT json_agg(json_build_object(
                             'id', id, 'uuid', uuid, 'status', status,
                             'startTime', "startTime", 'endTime', "endTime",
                             'duration', duration, 'testRunId', "testRunId",
                             'name', name
                         ) ORDER BY ordinal)
                         FROM history WHERE ordinal <= 10), '[]'::json)
)::text AS snapshot FROM run
"#;

pub(super) fn authenticate_read(
    state: &AppState,
    headers: &HeaderMap,
    requested_run_id: &str,
) -> Result<i32, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ));
    }
    parse_run_id(requested_run_id).ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "RUN_VALIDATION",
            "Invalid run id".into(),
        )
    })
}

async fn attachment_tables(state: &AppState) -> Result<(bool, bool), ApiError> {
    let row = state.db.query_one(
        "SELECT to_regclass('public.test_attachment') IS NOT NULL, to_regclass('public.test_step_attachment') IS NOT NULL",
        &[],
    ).await.map_err(read_error)?;
    Ok((row.get(0), row.get(1)))
}

pub(super) async fn get_snapshot(
    State(state): State<AppState>,
    Path((project_id, requested_run_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let run_id = authenticate_read(&state, &headers, &requested_run_id)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let attachment_sql = match attachment_tables(&state).await? {
        (true, true) => format!("{ATTACHMENTS} UNION ALL {STEP_ATTACHMENTS}"),
        (true, false) => ATTACHMENTS.to_owned(),
        (false, true) => STEP_ATTACHMENTS.to_owned(),
        (false, false) => "SELECT NULL::text AS id WHERE FALSE".to_owned(),
    };
    let statement = SNAPSHOT_SQL.replace("__ATTACHMENTS__", &attachment_sql);
    let row = state
        .db
        .query_opt(&statement, &[&run_id, &project_id])
        .await
        .map_err(read_error)?;
    row.map(|row| {
        (
            [(CONTENT_TYPE, "application/json")],
            row.get::<_, String>("snapshot"),
        )
            .into_response()
    })
    .ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            format!("Test run not found: {requested_run_id}"),
        )
    })
}

pub(super) async fn get_attachment(
    State(state): State<AppState>,
    Path((project, requested_run_id, id)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let run_id = authenticate_read(&state, &headers, &requested_run_id)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let (has_modern, has_legacy) = attachment_tables(&state).await?;
    let limit = crate::result_writes::INLINE_ATTACHMENT_MAX_BYTES as i32;
    let params: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[&run_id, &project, &id, &limit];
    let mut row = None;
    if has_modern {
        row = state.db.query_opt(r#"
            SELECT json_build_object('id', attachment.id::text, 'name', attachment.name, 'type', attachment.type,
                'source', attachment.source, 'storageType', attachment."storageType",
                'storageBucket', attachment."storageBucket", 'storageConnectionId', attachment."storageConnectionId",
                'objectKey', attachment."objectKey", 'size', attachment.size, 'checksum', attachment.checksum,
                'contentBase64', CASE WHEN octet_length(attachment.content) <= $4 THEN encode(attachment.content, 'base64') END),
                COALESCE(octet_length(attachment.content) > $4, FALSE)
            FROM public.test_attachment AS attachment
            LEFT JOIN public.test_step AS step ON step.id = attachment."stepId"
            JOIN public.test_result AS result ON result.id = COALESCE(attachment."testResultId", step."testResultId")
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
              AND attachment.id::text = $3
        "#, params).await.map_err(read_error)?;
    }
    if row.is_none() && has_legacy {
        row = state.db.query_opt(r#"
            SELECT json_build_object('id', attachment.id::text, 'name', attachment.name, 'type', attachment.type,
                'source', attachment.source,
                'contentText', CASE WHEN octet_length(attachment.content) <= $4 THEN attachment.content END),
                COALESCE(octet_length(attachment.content) > $4, FALSE)
            FROM public.test_step_attachment AS attachment
            JOIN public.test_step AS step ON step.id = attachment."stepId"
            JOIN public.test_result AS result ON result.id = step."testResultId"
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
              AND attachment.id::text = $3
        "#, params).await.map_err(read_error)?;
    }
    let attachment = match row {
        Some(row) if row.get::<_, bool>(1) => {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "ATTACHMENT_TOO_LARGE",
                "Inline attachment exceeds reader limit".into(),
            ));
        }
        Some(row) => row.get::<_, Value>(0),
        None => Value::Null,
    };
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "attachment": attachment}),
    ))
}

fn read_error(error: tokio_postgres::Error) -> ApiError {
    eprintln!("Run results snapshot query failed: {error}");
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "Unable to read the results snapshot".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::SNAPSHOT_SQL;

    #[test]
    fn snapshot_uses_ordinal_for_order_without_returning_it() {
        assert!(SNAPSHOT_SQL.contains("ORDER BY ordinal)"));
        assert!(SNAPSHOT_SQL.contains("FROM history WHERE ordinal <= 10"));
        // `ordinal` must never reach the caller.
        assert!(!SNAPSHOT_SQL.contains("'ordinal', ordinal"));
    }

    #[test]
    fn snapshot_history_keys_follow_the_bun_order() {
        // jsonb reorders keys, so the history object is built explicitly. The
        // caller strips `name` and keeps the remaining order, which must match
        // the Bun query: id, uuid, status, startTime, endTime, duration, testRunId.
        let start = SNAPSHOT_SQL.find("'history',").expect("history projection");
        let projection = &SNAPSHOT_SQL[start..];
        let mut previous = 0usize;
        for key in [
            "'id',",
            "'uuid',",
            "'status',",
            "'startTime',",
            "'endTime',",
            "'duration',",
            "'testRunId',",
            "'name',",
        ] {
            let at = projection
                .find(key)
                .unwrap_or_else(|| panic!("missing {key} in history"));
            assert!(at > previous, "history key {key} is out of order");
            previous = at;
        }
        assert!(!projection.contains("to_jsonb(history)"));
    }
}
