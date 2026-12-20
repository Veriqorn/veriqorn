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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultInput {
    project_id: String,
    run_id: i32,
    id: String,
    uuid: String,
    name: String,
    status: String,
    start_time: String,
    end_time: String,
    labels_json: String,
    parameters_json: Option<String>,
    time_zone: String,
}

pub async fn create_result(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<ResultInput>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let row = writer.query_opt(r#"INSERT INTO test_result (id, uuid, name, status, "startTime", "endTime", labels, parameters, "testRunId")
      SELECT $1::text::uuid, $2::text::uuid, $3, $4::text::test_result_status_enum, $5::text::timestamptz AT TIME ZONE $7, $6::text::timestamptz AT TIME ZONE $7, $8::text::json, $9::text::json, run.id
      FROM test_run run WHERE run.id = $10 AND (run."projectId" = $11 OR ($11 = 'default' AND run."projectId" IS NULL)) RETURNING id::text"#,
      &[&input.id, &input.uuid, &input.name, &input.status, &input.start_time, &input.end_time, &input.time_zone, &input.labels_json, &input.parameters_json, &input.run_id, &project]).await
      .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Unable to save Allure result".into()))?;
    let row = row.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "RUN_NOT_FOUND",
            "Run not found".into(),
        )
    })?;
    let id: String = row.get(0);
    Ok(Json(json!({"projectId": project, "id": id})))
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepInput {
    project_id: String,
    run_id: i32,
    result_id: String,
    parent_step_id: Option<String>,
    name: String,
    status: String,
    stage: String,
    start_time: String,
    end_time: String,
    status_details_json: Option<String>,
    parameters_json: Option<String>,
    time_zone: String,
}

pub async fn create_step(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<StepInput>,
) -> Result<Json<Value>, ApiError> {
    let writer = scoped_writer(&state, &headers, &project, &input.project_id)?;
    let row = writer.query_opt(r#"
        INSERT INTO test_step (
            name, status, stage, "startTime", "endTime", "statusDetails", parameters,
            "parentStepId", "testResultId"
        )
        SELECT $1, $2, $3, $4::text::timestamptz AT TIME ZONE $6, $5::text::timestamptz AT TIME ZONE $6,
            $7::text::json, $8::text::json, parent.id, result.id
        FROM test_result AS result
        JOIN test_run AS run ON run.id = result."testRunId"
        LEFT JOIN test_step AS parent ON parent.id = $9::text::uuid AND parent."testResultId" = result.id
        WHERE result.id = $10::text::uuid AND run.id = $11
          AND (run."projectId" = $12 OR ($12 = 'default' AND run."projectId" IS NULL))
          AND ($9::text IS NULL OR parent.id IS NOT NULL)
        RETURNING id::text
    "#, &[
        &input.name, &input.status, &input.stage, &input.start_time, &input.end_time, &input.time_zone,
        &input.status_details_json, &input.parameters_json, &input.parent_step_id, &input.result_id, &input.run_id, &project,
    ]).await.map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Unable to save Allure step".into()))?;
    let row = row.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "ALLURE_STEP_PARENT_NOT_FOUND",
            "Result or parent step not found".into(),
        )
    })?;
    let id: String = row.get(0);
    Ok(Json(
        json!({"projectId": project, "resultId": input.result_id, "id": id}),
    ))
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
    let insert = match input.storage_mode {
        AttachmentStorageMode::TestAttachment => {
            r#"INSERT INTO test_attachment (name, type, source, "storageType", "stepId", "testResultId")
               SELECT $1, $2, $3, 'database', step.id, result.id"#
        }
        AttachmentStorageMode::TestStepAttachment => {
            r#"INSERT INTO test_step_attachment (name, type, source, "stepId")
               SELECT $1, $2, $3, step.id"#
        }
    };
    let sql = format!(
        r#"{insert}
        FROM test_step AS step
        JOIN test_result AS result ON result.id = step."testResultId"
        JOIN test_run AS run ON run.id = result."testRunId"
        WHERE step.id = $4::text::uuid AND result.id = $5::text::uuid AND run.id = $6
          AND (run."projectId" = $7 OR ($7 = 'default' AND run."projectId" IS NULL))
        RETURNING id::text"#
    );
    let row = writer
        .query_opt(
            &sql,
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
        .await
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
    let id: String = row.get(0);
    Ok(Json(json!({
        "projectId": project, "resultId": input.result_id, "stepId": input.step_id, "id": id,
    })))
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
    let row = writer.query_opt(r#"
        INSERT INTO public.test_attachment (id, name, type, source, content, "testResultId", "storageType",
            "storageConnectionId", "storageBucket", "objectKey", size, checksum)
        SELECT $1::text::uuid, $2, $3, $4, $5, result.id, $6, $7, $8, $9, $10, $11
        FROM public.test_result AS result JOIN public.test_run AS run ON run.id = result."testRunId"
        WHERE result.id = $12::text::uuid AND run.id = $13
          AND (run."projectId" = $14 OR ($14 = 'default' AND run."projectId" IS NULL))
        RETURNING id::text
    "#, &[
        &input.attachment_id, &input.name, &input.content_type, &input.source, &content, &storage_type,
        &input.storage_connection_id, &input.storage_bucket, &input.object_key, &input.size,
        &input.checksum, &input.result_id, &input.run_id, &project,
    ]).await.map_err(|_| ApiError(
        StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", "Unable to save Allure result attachment".into(),
    ))?.ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "ALLURE_RESULT_NOT_FOUND", "Result not found".into()))?;
    let id: String = row.get(0);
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
