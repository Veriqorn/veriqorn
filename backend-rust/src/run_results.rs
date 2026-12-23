use tokio_postgres::{Error, GenericClient, Row};
use uuid::Uuid;

// Two parts, because a condition over both columns would read the attachments of
// all runs. The third is the table that old installations have filled.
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
UNION ALL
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

/// Everything that the results page of a run needs, as JSON: `results`, `steps`,
/// `attachments` without content, and `history` with the last ten results of each
/// test. `None` when the project has no such run.
pub(crate) async fn fetch_snapshot(
    db: &(impl GenericClient + Sync),
    project: &str,
    run_id: i32,
) -> Result<Option<String>, Error> {
    let statement = SNAPSHOT_SQL.replace("__ATTACHMENTS__", ATTACHMENTS);
    let row = db.query_opt(&statement, &[&run_id, &project]).await?;
    Ok(row.map(|row| row.get("snapshot")))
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
}

/// Finds an attachment of a run.
pub(crate) async fn fetch_attachment(
    db: &(impl GenericClient + Sync),
    project: &str,
    run_id: i32,
    id: &str,
) -> Result<Option<StoredAttachment>, Error> {
    // Comparing the id as text would read the whole table.
    if id.len() == 36 && Uuid::try_parse(id).is_ok() {
        let row = db.query_opt(r#"
            SELECT attachment.id::text AS id, attachment.name, attachment.type, attachment.source,
                attachment."storageType", attachment."storageBucket", attachment."storageConnectionId",
                attachment."objectKey", attachment.size, attachment.checksum,
                attachment.content
            FROM public.test_attachment AS attachment
            LEFT JOIN public.test_step AS step ON step.id = attachment."stepId"
            JOIN public.test_result AS result ON result.id = COALESCE(attachment."testResultId", step."testResultId")
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
              AND attachment.id = $3::text::uuid
        "#, &[&run_id, &project, &id]).await?;
        return Ok(row.map(|row| StoredAttachment {
            content: StoredContent::Bytes(row.get("content")),
            row,
        }));
    }
    let number = id.parse::<i32>().ok();
    let Some(number) = number.filter(|number| number.to_string() == id) else {
        return Ok(None);
    };
    let row = db.query_opt(r#"
        SELECT attachment.id::text AS id, attachment.name, attachment.type, attachment.source,
            NULL::text AS "storageType", NULL::text AS "storageBucket", NULL::text AS "storageConnectionId",
            NULL::text AS "objectKey", NULL::integer AS size, NULL::text AS checksum,
            attachment.content
        FROM public.test_step_attachment AS attachment
        JOIN public.test_step AS step ON step.id = attachment."stepId"
        JOIN public.test_result AS result ON result.id = step."testResultId"
        JOIN public.test_run AS run ON run.id = result."testRunId"
        WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
          AND attachment.id = $3
    "#, &[&run_id, &project, &number]).await?;
    Ok(row.map(|row| StoredAttachment {
        content: StoredContent::Text(row.get("content")),
        row,
    }))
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
