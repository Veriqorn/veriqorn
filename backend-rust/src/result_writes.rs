use tokio_postgres::{Error, GenericClient, ToStatement};
use uuid::Uuid;

/// A new test result. The times are ISO times, and `time_zone` is the zone that
/// the timestamp columns of the database are in. `status` is `passed`, `failed`,
/// `broken` or `skipped`; the database refuses anything else.
pub struct ResultInput {
    pub(crate) project_id: String,
    pub(crate) run_id: i32,
    pub(crate) id: String,
    /// The same test keeps it from run to run, and its retries share it.
    pub(crate) uuid: String,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) start_time: String,
    pub(crate) end_time: String,
    pub(crate) labels_json: String,
    pub(crate) parameters_json: Option<String>,
    pub(crate) time_zone: String,
}

/// Writes a result and returns its id, or `None` when the project has no such run.
pub(crate) async fn insert_result(
    db: &(impl GenericClient + Sync),
    result: &ResultInput,
) -> Result<Option<String>, Error> {
    let row = db
        .query_opt(
            r#"
        INSERT INTO test_result (id, uuid, name, status, "startTime", "endTime", labels, parameters, "testRunId")
        SELECT $1::text::uuid, $2::text::uuid, $3, $4::text::test_result_status_enum,
            $5::text::timestamptz AT TIME ZONE $7, $6::text::timestamptz AT TIME ZONE $7,
            $8::text::json, $9::text::json, run.id
        FROM test_run AS run
        WHERE run.id = $10 AND (run."projectId" = $11 OR ($11 = 'default' AND run."projectId" IS NULL))
        RETURNING id::text
    "#,
            &[
                &result.id,
                &result.uuid,
                &result.name,
                &result.status,
                &result.start_time,
                &result.end_time,
                &result.time_zone,
                &result.labels_json,
                &result.parameters_json,
                &result.run_id,
                &result.project_id,
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// A new step of a result. The parent must be a step of the same result.
pub struct StepInput {
    pub(crate) project_id: String,
    pub(crate) run_id: i32,
    pub(crate) result_id: String,
    pub(crate) parent_step_id: Option<String>,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) stage: String,
    pub(crate) start_time: String,
    pub(crate) end_time: String,
    pub(crate) status_details_json: Option<String>,
    pub(crate) parameters_json: Option<String>,
    pub(crate) time_zone: String,
}

pub(crate) const INSERT_STEP: &str = r#"
        INSERT INTO test_step (
            id, name, status, stage, "startTime", "endTime", "statusDetails", parameters,
            "parentStepId", "testResultId"
        )
        SELECT $13::text::uuid, $1, $2, $3,
            $4::text::timestamptz AT TIME ZONE $6, $5::text::timestamptz AT TIME ZONE $6,
            $7::text::json, $8::text::json, parent.id, result.id
        FROM test_result AS result
        JOIN test_run AS run ON run.id = result."testRunId"
        LEFT JOIN test_step AS parent ON parent.id = $9::text::uuid AND parent."testResultId" = result.id
        WHERE result.id = $10::text::uuid AND run.id = $11
          AND (run."projectId" = $12 OR ($12 = 'default' AND run."projectId" IS NULL))
          AND ($9::text IS NULL OR parent.id IS NOT NULL)
        RETURNING id::text
    "#;

/// Writes a step and returns its id, or `None` when the project has no such
/// result or the result has no such parent. `statement` is [`INSERT_STEP`],
/// as text or prepared.
///
/// Steps that start in the same millisecond are shown in the order of their ids.
/// The ids of one process grow, so write the steps in the order of the report.
pub(crate) async fn insert_step_with(
    db: &(impl GenericClient + Sync),
    statement: &(impl ToStatement + ?Sized + Sync + Send),
    step: &StepInput,
) -> Result<Option<String>, Error> {
    let row = db
        .query_opt(
            statement,
            &[
                &step.name,
                &step.status,
                &step.stage,
                &step.start_time,
                &step.end_time,
                &step.time_zone,
                &step.status_details_json,
                &step.parameters_json,
                &step.parent_step_id,
                &step.result_id,
                &step.run_id,
                &step.project_id,
                &Uuid::now_v7().to_string(),
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// A row of `test_attachment`. The file belongs to a result, and to one of its
/// steps when there is a `step_id`.
pub(crate) struct NewAttachment<'a> {
    pub(crate) id: &'a str,
    pub(crate) project_id: &'a str,
    pub(crate) run_id: i32,
    pub(crate) result_id: &'a str,
    pub(crate) step_id: Option<&'a str>,
    pub(crate) name: &'a str,
    pub(crate) content_type: &'a str,
    /// The name of the file in the report.
    pub(crate) source: &'a str,
    /// Empty while the report names a file that has not arrived.
    pub(crate) content: AttachmentContent<'a>,
}

/// The content columns of `test_attachment`: the bytes, or the place of the
/// object that has them.
pub(crate) struct AttachmentContent<'a> {
    pub(crate) bytes: Option<&'a [u8]>,
    /// `database`, `minio` or `s3`.
    pub(crate) storage_type: &'a str,
    pub(crate) connection_id: Option<&'a str>,
    pub(crate) bucket: Option<&'a str>,
    pub(crate) object_key: Option<&'a str>,
    pub(crate) size: Option<i32>,
    /// SHA-256 in hex.
    pub(crate) checksum: Option<&'a str>,
}

impl Default for AttachmentContent<'_> {
    fn default() -> Self {
        Self {
            bytes: None,
            storage_type: "database",
            connection_id: None,
            bucket: None,
            object_key: None,
            size: None,
            checksum: None,
        }
    }
}

pub(crate) const INSERT_ATTACHMENT: &str = r#"
        INSERT INTO public.test_attachment (id, name, type, source, content, "testResultId", "stepId",
            "storageType", "storageConnectionId", "storageBucket", "objectKey", size, checksum)
        SELECT $1::text::uuid, $2, $3, $4, $5, result.id, step.id, $6, $7, $8, $9, $10, $11
        FROM public.test_result AS result
        JOIN public.test_run AS run ON run.id = result."testRunId"
        LEFT JOIN public.test_step AS step ON step.id = $15::text::uuid AND step."testResultId" = result.id
        WHERE result.id = $12::text::uuid AND run.id = $13
          AND (run."projectId" = $14 OR ($14 = 'default' AND run."projectId" IS NULL))
          AND ($15::text IS NULL OR step.id IS NOT NULL)
        RETURNING id::text
    "#;

/// Writes the row of an attachment and returns its id, or `None` when the project
/// has no such result or the result has no such step. `statement` is
/// [`INSERT_ATTACHMENT`], as text or prepared.
pub(crate) async fn insert_attachment_with(
    db: &(impl GenericClient + Sync),
    statement: &(impl ToStatement + ?Sized + Sync + Send),
    attachment: &NewAttachment<'_>,
) -> Result<Option<String>, Error> {
    let content = &attachment.content;
    let row = db
        .query_opt(
            statement,
            &[
                &attachment.id,
                &attachment.name,
                &attachment.content_type,
                &attachment.source,
                &content.bytes,
                &content.storage_type,
                &content.connection_id,
                &content.bucket,
                &content.object_key,
                &content.size,
                &content.checksum,
                &attachment.result_id,
                &attachment.run_id,
                &attachment.project_id,
                &attachment.step_id,
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}
