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
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio_postgres::{Error, GenericClient, Row};
use uuid::Uuid;

// Two parts, because a condition over both columns would read the attachments of
// all runs.
const ATTACHMENTS: &str = r#"
SELECT ta.id::text AS id, ta.name, ta.type, ta.source, ta."stepId"::text AS "stepId",
    ta."testResultId"::text AS "testResultId"
FROM public.test_attachment ta
JOIN results tr ON tr.id = ta."testResultId"
UNION ALL
SELECT ta.id::text AS id, ta.name, ta.type, ta.source, ta."stepId"::text AS "stepId",
    ts."testResultId"::text AS "testResultId"
FROM public.test_attachment ta
JOIN steps ts ON ts.id = ta."stepId"
WHERE ta."testResultId" IS NULL
"#;

const STEP_ATTACHMENTS: &str = r#"
SELECT tsa.id::text AS id, tsa.name, tsa.type, tsa.source, tsa."stepId"::text AS "stepId",
    ts."testResultId"::text AS "testResultId"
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
    WHERE (historical_run."projectId" = $2 OR ($2 = 'default' AND historical_run."projectId" IS NULL))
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

/// The tables with attachments. The server always has both, a database that only
/// Bun has used can lack one.
#[derive(Clone, Copy)]
pub(crate) struct AttachmentTables {
    modern: bool,
    /// `test_step_attachment`, which old installations have filled.
    legacy: bool,
}

impl AttachmentTables {
    pub(crate) const ALL: Self = Self {
        modern: true,
        legacy: true,
    };

    async fn find(db: &(impl GenericClient + Sync)) -> Result<Self, Error> {
        let row = db.query_one(
            "SELECT to_regclass('public.test_attachment') IS NOT NULL, to_regclass('public.test_step_attachment') IS NOT NULL",
            &[],
        ).await?;
        Ok(Self {
            modern: row.get(0),
            legacy: row.get(1),
        })
    }
}

/// Everything that the results page of a run needs, as JSON: `results`, `steps`,
/// `attachments` without content, and `history` with the last ten results of each
/// test. `None` when the project has no such run.
pub(crate) async fn fetch_snapshot(
    db: &(impl GenericClient + Sync),
    tables: AttachmentTables,
    project: &str,
    run_id: i32,
) -> Result<Option<String>, Error> {
    let attachments = match (tables.modern, tables.legacy) {
        (true, true) => format!("{ATTACHMENTS} UNION ALL {STEP_ATTACHMENTS}"),
        (true, false) => ATTACHMENTS.to_owned(),
        (false, true) => STEP_ATTACHMENTS.to_owned(),
        (false, false) => "SELECT NULL::text AS id WHERE FALSE".to_owned(),
    };
    let statement = SNAPSHOT_SQL.replace("__ATTACHMENTS__", &attachments);
    let row = db.query_opt(&statement, &[&run_id, &project]).await?;
    Ok(row.map(|row| row.get("snapshot")))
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
    let tables = AttachmentTables::find(&*state.db)
        .await
        .map_err(read_error)?;
    fetch_snapshot(&*state.db, tables, &project_id, run_id)
        .await
        .map_err(read_error)?
        .map(|snapshot| ([(CONTENT_TYPE, "application/json")], snapshot).into_response())
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "RUN_NOT_FOUND",
                format!("Test run not found: {requested_run_id}"),
            )
        })
}

/// The content that an attachment has in the database.
pub(crate) enum StoredContent {
    Bytes(Option<Vec<u8>>),
    /// From `test_step_attachment`: plain text, or `base64:` and the bytes.
    Text(Option<String>),
}

pub(crate) struct StoredAttachment {
    /// `id`, `name`, `type`, `source`, and the columns that say where the object
    /// is. For the old table these are NULL.
    pub(crate) row: Row,
    pub(crate) content: StoredContent,
    /// The content is longer than the caller takes, and was left out.
    pub(crate) too_large: bool,
}

/// Finds an attachment of a run. Content of more than `limit` bytes is left out.
pub(crate) async fn fetch_attachment(
    db: &(impl GenericClient + Sync),
    tables: AttachmentTables,
    project: &str,
    run_id: i32,
    id: &str,
    limit: i32,
) -> Result<Option<StoredAttachment>, Error> {
    // Comparing the id as text would read the whole table.
    if tables.modern && id.len() == 36 && Uuid::try_parse(id).is_ok() {
        let row = db.query_opt(r#"
            SELECT attachment.id::text AS id, attachment.name, attachment.type, attachment.source,
                attachment."storageType", attachment."storageBucket", attachment."storageConnectionId",
                attachment."objectKey", attachment.size, attachment.checksum,
                CASE WHEN octet_length(attachment.content) <= $4 THEN attachment.content END AS content,
                COALESCE(octet_length(attachment.content) > $4, FALSE) AS too_large
            FROM public.test_attachment AS attachment
            LEFT JOIN public.test_step AS step ON step.id = attachment."stepId"
            JOIN public.test_result AS result ON result.id = COALESCE(attachment."testResultId", step."testResultId")
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
              AND attachment.id = $3::text::uuid
        "#, &[&run_id, &project, &id, &limit]).await?;
        return Ok(row.map(|row| StoredAttachment {
            content: StoredContent::Bytes(row.get("content")),
            too_large: row.get("too_large"),
            row,
        }));
    }
    let number = id.parse::<i32>().ok();
    let Some(number) = number.filter(|number| tables.legacy && number.to_string() == id) else {
        return Ok(None);
    };
    let row = db.query_opt(r#"
        SELECT attachment.id::text AS id, attachment.name, attachment.type, attachment.source,
            NULL::text AS "storageType", NULL::text AS "storageBucket", NULL::text AS "storageConnectionId",
            NULL::text AS "objectKey", NULL::integer AS size, NULL::text AS checksum,
            CASE WHEN octet_length(attachment.content) <= $4 THEN attachment.content END AS content,
            COALESCE(octet_length(attachment.content) > $4, FALSE) AS too_large
        FROM public.test_step_attachment AS attachment
        JOIN public.test_step AS step ON step.id = attachment."stepId"
        JOIN public.test_result AS result ON result.id = step."testResultId"
        JOIN public.test_run AS run ON run.id = result."testRunId"
        WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
          AND attachment.id = $3
    "#, &[&run_id, &project, &number, &limit]).await?;
    Ok(row.map(|row| StoredAttachment {
        content: StoredContent::Text(row.get("content")),
        too_large: row.get("too_large"),
        row,
    }))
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
    let tables = AttachmentTables::find(&*state.db)
        .await
        .map_err(read_error)?;
    let limit = crate::result_writes::INLINE_ATTACHMENT_MAX_BYTES as i32;
    let attachment = match fetch_attachment(&*state.db, tables, &project, run_id, &id, limit)
        .await
        .map_err(read_error)?
    {
        Some(attachment) if attachment.too_large => {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "ATTACHMENT_TOO_LARGE",
                "Inline attachment exceeds reader limit".into(),
            ));
        }
        Some(attachment) => attachment_json(&attachment),
        None => Value::Null,
    };
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "attachment": attachment}),
    ))
}

fn attachment_json(attachment: &StoredAttachment) -> Value {
    let row = &attachment.row;
    let text = |name| row.get::<_, Option<&str>>(name);
    let mut payload = json!({
        "id": text("id"), "name": text("name"), "type": text("type"), "source": text("source"),
    });
    match &attachment.content {
        StoredContent::Bytes(content) => {
            for name in [
                "storageType",
                "storageBucket",
                "storageConnectionId",
                "objectKey",
                "checksum",
            ] {
                payload[name] = json!(text(name));
            }
            payload["size"] = json!(row.get::<_, Option<i32>>("size"));
            payload["contentBase64"] =
                json!(content.as_ref().map(|content| STANDARD.encode(content)));
        }
        StoredContent::Text(content) => payload["contentText"] = json!(content),
    }
    payload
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
