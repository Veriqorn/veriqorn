//! What the rows of `test_attachment` say about objects.

use super::ObjectLocation;
use crate::server::error::HttpError;
use tokio_postgres::{Transaction, types::ToSql};

/// The objects that no row needs once these runs are deleted. Call it in the
/// transaction of the delete, while the rows are still there, and
/// [`super::discard`] the result after the commit.
///
/// An object stays when an attachment of another run has its bucket and key,
/// whatever its connection: two connections can lead to one bucket.
pub async fn objects_of_runs(
    transaction: &Transaction<'_>,
    run_ids: &[i32],
) -> Result<Vec<ObjectLocation>, HttpError> {
    let results = r#"SELECT id FROM public.test_result WHERE "testRunId" = ANY($1)"#;
    objects_of(transaction, results, &run_ids).await
}

/// [`objects_of_runs`] for the deletion of results.
pub async fn objects_of_results(
    transaction: &Transaction<'_>,
    result_ids: &[String],
) -> Result<Vec<ObjectLocation>, HttpError> {
    let results = "SELECT id FROM public.test_result WHERE id = ANY($1::text[]::uuid[])";
    objects_of(transaction, results, &result_ids).await
}

/// `results` is the query for the ids of the results, with `ids` as `$1`.
async fn objects_of(
    transaction: &Transaction<'_>,
    results: &str,
    ids: &(dyn ToSql + Sync),
) -> Result<Vec<ObjectLocation>, HttpError> {
    // `doomed` are the attachments that the foreign keys delete with the runs.
    let rows = transaction
        .query(
            &format!(
                r#"
        WITH RECURSIVE results AS ({results}), steps AS (
            SELECT id FROM public.test_step WHERE "testResultId" IN (SELECT id FROM results)
            UNION
            SELECT child.id FROM public.test_step AS child
            JOIN steps ON child."parentStepId" = steps.id
        ), doomed AS (
            SELECT id FROM public.test_attachment
            WHERE "testResultId" IN (SELECT id FROM results)
            UNION
            SELECT id FROM public.test_attachment WHERE "stepId" IN (SELECT id FROM steps)
        ), objects AS (
            SELECT DISTINCT "storageType", "storageConnectionId", "storageBucket", "objectKey"
            FROM public.test_attachment
            WHERE id IN (SELECT id FROM doomed)
              AND "storageBucket" IS NOT NULL AND "objectKey" IS NOT NULL
        ), kept AS (
            SELECT "storageBucket", "objectKey" FROM public.test_attachment AS attachment
            WHERE NOT EXISTS (SELECT 1 FROM doomed WHERE doomed.id = attachment.id)
        )
        SELECT objects.*, NULL::integer AS size FROM objects
        WHERE NOT EXISTS (
            SELECT 1 FROM kept
            WHERE kept."storageBucket" = objects."storageBucket"
              AND kept."objectKey" = objects."objectKey"
        )
    "#
            ),
            &[ids],
        )
        .await?;
    let mut locations = Vec::new();
    for row in &rows {
        locations.extend(ObjectLocation::from_row(row)?);
    }
    Ok(locations)
}
