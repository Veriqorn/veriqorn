use super::{ApiError, AppState, constant_time_eq};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Error, GenericClient, ToStatement};
use uuid::Uuid;

/// A new test result. The times are ISO times, and `time_zone` is the zone that
/// the timestamp columns of the database are in. `status` is `passed`, `failed`,
/// `broken` or `skipped`; the database refuses anything else.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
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

pub async fn create_result(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<ResultInput>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let id = insert_result(writer, &input)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to save Allure result".into(),
            )
        })?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "RUN_NOT_FOUND",
                "Run not found".into(),
            )
        })?;
    Ok(Json(json!({"projectId": project, "id": id})))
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

fn scoped_writer<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
    project: &str,
    input_project: &str,
) -> Result<&'a tokio_postgres::Client, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ));
    }
    if input_project != project {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT",
            "Project does not match".into(),
        ));
    }
    state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })
}

/// A new step of a result. The parent must be a step of the same result.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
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

pub async fn create_step(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<StepInput>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let id = insert_step(writer, &input)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to save Allure step".into(),
            )
        })?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "ALLURE_STEP_PARENT_NOT_FOUND",
                "Result or parent step not found".into(),
            )
        })?;
    Ok(Json(
        json!({"projectId": project, "resultId": input.result_id, "id": id}),
    ))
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
/// result or the result has no such parent.
///
/// Steps that start in the same millisecond are shown in the order of their ids.
/// The ids of one process grow, so write the steps in the order of the report.
pub(crate) async fn insert_step(
    db: &(impl GenericClient + Sync),
    step: &StepInput,
) -> Result<Option<String>, Error> {
    insert_step_with(db, INSERT_STEP, step).await
}

/// [`insert_step`] with [`INSERT_STEP`] as a prepared statement, for many rows.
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
/// has no such result or the result has no such step.
pub(crate) async fn insert_attachment(
    db: &(impl GenericClient + Sync),
    attachment: &NewAttachment<'_>,
) -> Result<Option<String>, Error> {
    insert_attachment_with(db, INSERT_ATTACHMENT, attachment).await
}

/// [`insert_attachment`] with [`INSERT_ATTACHMENT`] as a prepared statement, for many rows.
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

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentStorageMode {
    TestAttachment,
    TestStepAttachment,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentReference {
    project_id: String,
    run_id: i32,
    result_id: String,
    step_id: String,
    storage_mode: AttachmentStorageMode,
    name: String,
    #[serde(rename = "type")]
    content_type: String,
    source: String,
}

pub async fn create_attachment_reference(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<AttachmentReference>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let id = match input.storage_mode {
        AttachmentStorageMode::TestAttachment => {
            let attachment = NewAttachment {
                id: &Uuid::now_v7().to_string(),
                project_id: &project,
                run_id: input.run_id,
                result_id: &input.result_id,
                step_id: Some(&input.step_id),
                name: &input.name,
                content_type: &input.content_type,
                source: &input.source,
                content: AttachmentContent::default(),
            };
            insert_attachment(writer, &attachment).await
        }
        AttachmentStorageMode::TestStepAttachment => {
            insert_step_attachment(writer, &project, &input).await
        }
    }
    .map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Unable to save Allure attachment reference".into(),
        )
    })?
    .ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "ALLURE_STEP_NOT_FOUND",
            "Step not found".into(),
        )
    })?;
    Ok(Json(json!({
        "projectId": project, "resultId": input.result_id, "stepId": input.step_id, "id": id,
    })))
}

/// Writes to the table of old installations. New files go to `test_attachment`.
async fn insert_step_attachment(
    db: &(impl GenericClient + Sync),
    project: &str,
    input: &AttachmentReference,
) -> Result<Option<String>, Error> {
    let row = db
        .query_opt(
            r#"
        INSERT INTO test_step_attachment (name, type, source, "stepId")
        SELECT $1, $2, $3, step.id
        FROM test_step AS step
        JOIN test_result AS result ON result.id = step."testResultId"
        JOIN test_run AS run ON run.id = result."testRunId"
        WHERE step.id = $4::text::uuid AND result.id = $5::text::uuid AND run.id = $6
          AND (run."projectId" = $7 OR ($7 = 'default' AND run."projectId" IS NULL))
        RETURNING id::text
    "#,
            &[
                &input.name,
                &input.content_type,
                &input.source,
                &input.step_id,
                &input.result_id,
                &input.run_id,
                &project,
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ObjectStorageType {
    Minio,
    S3,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectMetadata {
    project_id: String,
    run_id: i32,
    attachment_id: String,
    content_type: String,
    storage_type: ObjectStorageType,
    storage_connection_id: Option<String>,
    storage_bucket: Option<String>,
    object_key: Option<String>,
    size: i32,
    checksum: String,
}

pub async fn update_object_metadata(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<ObjectMetadata>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let storage_type = match input.storage_type {
        ObjectStorageType::Minio => "minio",
        ObjectStorageType::S3 => "s3",
    };
    let row = writer
        .query_opt(
            r#"
        UPDATE test_attachment AS attachment
        SET content = NULL, type = $1, "storageType" = $2, "storageConnectionId" = $3,
            "storageBucket" = $4, "objectKey" = $5, size = $6, checksum = $7
        FROM test_result AS result JOIN test_run AS run ON run.id = result."testRunId"
        WHERE attachment.id = $8::text::uuid AND run.id = $9
          AND (run."projectId" = $10 OR ($10 = 'default' AND run."projectId" IS NULL))
          AND result.id = COALESCE(attachment."testResultId", (
              SELECT step."testResultId" FROM test_step AS step WHERE step.id = attachment."stepId"
          ))
        RETURNING attachment.id::text
    "#,
            &[
                &input.content_type,
                &storage_type,
                &input.storage_connection_id,
                &input.storage_bucket,
                &input.object_key,
                &input.size,
                &input.checksum,
                &input.attachment_id,
                &input.run_id,
                &project,
            ],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to update Allure object metadata".into(),
            )
        })?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "ALLURE_ATTACHMENT_NOT_FOUND",
                "Attachment not found".into(),
            )
        })?;
    let id: String = row.get(0);
    Ok(Json(
        json!({"projectId": project, "runId": input.run_id, "id": id}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineMetadata {
    content_type: String,
    checksum: Option<String>,
}

pub const INLINE_ATTACHMENT_MAX_BYTES: usize = 2 * 1024 * 1024;
pub const RESULT_ATTACHMENT_REQUEST_MAX_BYTES: usize = 3 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeDeletion {
    project_id: String,
    run_id: i32,
    names: Vec<String>,
}

fn merge_deletion_failed(_: tokio_postgres::Error) -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "Unable to remove prior Allure results".into(),
    )
}

pub async fn delete_merge_results(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<MergeDeletion>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let tables = writer.query_one(
        "SELECT to_regclass('public.test_attachment') IS NOT NULL, \
         to_regclass('public.test_step_attachment') IS NOT NULL, to_regclass('public.test_artifact') IS NOT NULL", &[],
    ).await.map_err(merge_deletion_failed)?;

    // All selected rows are removed in one statement on the shared database connection.
    // Only fixed clauses for tables present in this schema are interpolated.
    let mut optional_deletions = String::new();
    if tables.get::<_, bool>(0) {
        optional_deletions.push_str(r#"
            removed_attachments AS (
                DELETE FROM public.test_attachment
                WHERE "testResultId" IN (SELECT id FROM targets) OR "stepId" IN (SELECT id FROM target_steps)
            ),"#);
    }
    if tables.get::<_, bool>(1) {
        optional_deletions.push_str(r#"
            removed_legacy_attachments AS (
                DELETE FROM public.test_step_attachment WHERE "stepId" IN (SELECT id FROM target_steps)
            ),"#);
    }
    if tables.get::<_, bool>(2) {
        optional_deletions.push_str(
            r#"
            removed_artifacts AS (
                DELETE FROM public.test_artifact WHERE "testResultId" IN (SELECT id FROM targets)
            ),"#,
        );
    }
    let sql = format!(
        r#"
        WITH targets AS MATERIALIZED (
            SELECT result.id FROM public.test_result AS result
            JOIN public.test_run AS run ON run.id = result."testRunId"
            WHERE run.id = $1 AND (run."projectId" = $2 OR ($2 = 'default' AND run."projectId" IS NULL))
              AND result.name COLLATE "C" = ANY($3::text[])
        ), target_steps AS MATERIALIZED (
            SELECT id FROM public.test_step WHERE "testResultId" IN (SELECT id FROM targets)
        ), {optional_deletions}
        removed_steps AS (
            DELETE FROM public.test_step WHERE id IN (SELECT id FROM target_steps)
        ), removed_results AS (
            DELETE FROM public.test_result WHERE id IN (SELECT id FROM targets) RETURNING id
        )
        SELECT count(*) FROM removed_results
    "#
    );
    let row = writer
        .query_one(&sql, &[&input.run_id, &project, &input.names])
        .await
        .map_err(merge_deletion_failed)?;
    let deleted: i64 = row.get(0);
    Ok(Json(
        json!({"projectId": project, "runId": input.run_id, "deleted": deleted}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum ResultAttachmentStorage {
    Database,
    Minio,
    S3,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultAttachment {
    project_id: String,
    run_id: i32,
    result_id: String,
    attachment_id: String,
    name: String,
    #[serde(rename = "type")]
    content_type: String,
    source: String,
    content_base64: Option<String>,
    storage_type: ResultAttachmentStorage,
    storage_connection_id: Option<String>,
    storage_bucket: Option<String>,
    object_key: Option<String>,
    size: i32,
    checksum: String,
}

fn valid_checksum(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub async fn create_result_attachment(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<ResultAttachment>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let invalid_content = || {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_ATTACHMENT_CONTENT",
            "Invalid attachment content or storage metadata".into(),
        )
    };
    let content = input
        .content_base64
        .as_ref()
        .map(|encoded| STANDARD.decode(encoded))
        .transpose()
        .map_err(|_| invalid_content())?;
    let storage_type = match (&content, input.storage_type) {
        (Some(bytes), ResultAttachmentStorage::Database)
            if bytes.len() <= INLINE_ATTACHMENT_MAX_BYTES
                && bytes.len() == input.size as usize
                && input.storage_connection_id.is_none()
                && input.storage_bucket.is_none()
                && input.object_key.is_none() =>
        {
            "database"
        }
        (None, ResultAttachmentStorage::Minio) => "minio",
        (None, ResultAttachmentStorage::S3) => "s3",
        _ => return Err(invalid_content()),
    };
    if input.size < 0 || !valid_checksum(&input.checksum) {
        return Err(invalid_content());
    }
    let attachment = NewAttachment {
        id: &input.attachment_id,
        project_id: &project,
        run_id: input.run_id,
        result_id: &input.result_id,
        step_id: None,
        name: &input.name,
        content_type: &input.content_type,
        source: &input.source,
        content: AttachmentContent {
            bytes: content.as_deref(),
            storage_type,
            connection_id: input.storage_connection_id.as_deref(),
            bucket: input.storage_bucket.as_deref(),
            object_key: input.object_key.as_deref(),
            size: Some(input.size),
            checksum: Some(&input.checksum),
        },
    };
    let id = insert_attachment(writer, &attachment)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to save Allure result attachment".into(),
            )
        })?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "ALLURE_RESULT_NOT_FOUND",
                "Result not found".into(),
            )
        })?;
    Ok(Json(
        json!({"projectId": project, "runId": input.run_id, "resultId": input.result_id, "id": id}),
    ))
}

pub async fn update_inline_content(
    State(state): State<AppState>,
    Path((project, run_id, storage, attachment_id)): Path<(
        String,
        i32,
        AttachmentStorageMode,
        String,
    )>,
    Query(input): Query<InlineMetadata>,
    headers: HeaderMap,
    content: Bytes,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &project)?;
    let row = match storage {
        AttachmentStorageMode::TestAttachment => {
            let checksum = input.checksum.filter(|value| valid_checksum(value))
                .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "INVALID_ATTACHMENT_CHECKSUM", "Invalid attachment checksum".into()))?;
            let size = content.len() as i32;
            writer.query_opt(r#"
                UPDATE test_attachment AS attachment
                SET content = $1, type = $2, "storageType" = 'database', "storageConnectionId" = NULL,
                    "storageBucket" = NULL, "objectKey" = NULL, size = $3, checksum = $4
                FROM test_result AS result JOIN test_run AS run ON run.id = result."testRunId"
                WHERE attachment.id = $5::text::uuid AND run.id = $6
                  AND (run."projectId" = $7 OR ($7 = 'default' AND run."projectId" IS NULL))
                  AND result.id = COALESCE(attachment."testResultId", (
                      SELECT step."testResultId" FROM test_step AS step WHERE step.id = attachment."stepId"
                  ))
                RETURNING attachment.id::text
            "#, &[&content.as_ref(), &input.content_type, &size, &checksum, &attachment_id, &run_id, &project]).await
        }
        AttachmentStorageMode::TestStepAttachment => {
            let encoded = format!("base64:{}", STANDARD.encode(&content));
            writer.query_opt(r#"
                UPDATE test_step_attachment AS attachment
                SET content = $1, type = $2
                FROM test_step AS step
                JOIN test_result AS result ON result.id = step."testResultId"
                JOIN test_run AS run ON run.id = result."testRunId"
                WHERE attachment.id::text = $3 AND attachment."stepId" = step.id AND run.id = $4
                  AND (run."projectId" = $5 OR ($5 = 'default' AND run."projectId" IS NULL))
                RETURNING attachment.id::text
            "#, &[&encoded, &input.content_type, &attachment_id, &run_id, &project]).await
        }
    }.map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Unable to update Allure inline content".into()))?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "ALLURE_ATTACHMENT_NOT_FOUND", "Attachment not found".into()))?;
    let id: String = row.get(0);
    Ok(Json(
        json!({"projectId": project, "runId": run_id, "id": id}),
    ))
}
