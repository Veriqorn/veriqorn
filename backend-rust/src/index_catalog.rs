use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct CatalogWriteRequest {
    value: String,
}

fn valid_generated_at(value: &Value) -> bool {
    value
        .get("generatedAt")
        .and_then(Value::as_str)
        .is_some_and(|generated_at| !generated_at.is_empty() && generated_at.len() <= 64)
}

fn valid_repository_ids(value: &Value) -> bool {
    value
        .get("repositoryIds")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().all(Value::is_string))
}

fn valid_summary(value: &Value) -> bool {
    value.is_object()
        && valid_generated_at(value)
        && valid_repository_ids(value)
        && value.get("chunkCount").and_then(Value::as_u64).is_some()
}

fn valid_full_catalog(value: &Value) -> bool {
    let Some(chunks) = value.get("chunks").and_then(Value::as_array) else {
        return false;
    };
    let Some(repository_ids) = value.get("repositoryIds").and_then(Value::as_array) else {
        return false;
    };
    value.is_object()
        && valid_generated_at(value)
        && valid_repository_ids(value)
        && chunks.iter().all(|chunk| {
            let Some(repository_id) = chunk.get("repositoryId").and_then(Value::as_str) else {
                return false;
            };
            chunk.is_object()
                && chunk.get("filePath").and_then(Value::as_str).is_some()
                && chunk.get("content").and_then(Value::as_str).is_some()
                && chunk.get("chunkIndex").and_then(Value::as_u64).is_some()
                && repository_ids
                    .iter()
                    .any(|id| id.as_str() == Some(repository_id))
                && chunk
                    .get("tokens")
                    .and_then(Value::as_array)
                    .is_some_and(|tokens| tokens.iter().all(Value::is_string))
        })
}

pub(super) fn catalog_setting_key(project_id: &str, kind: &str) -> Option<String> {
    let name = match kind {
        "summary" => "aiAnalysisIndexCatalog",
        "full" => "aiAnalysisIndexCatalogFull",
        _ => return None,
    };
    Some(format!("{name}:{project_id}"))
}

pub(super) fn validate_catalog(kind: &str, raw: &str) -> Result<Value, ApiError> {
    if raw.len() > MAX_CATALOG_BYTES {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INDEX_CATALOG_TOO_LARGE",
            "Index catalog exceeds the size limit".into(),
        ));
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_INDEX_CATALOG",
            "Index catalog is not valid JSON".into(),
        )
    })?;
    let valid = match kind {
        "summary" => valid_summary(&value),
        "full" => valid_full_catalog(&value),
        _ => false,
    };
    if valid {
        Ok(value)
    } else {
        Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_INDEX_CATALOG",
            "Index catalog does not match its key contract".into(),
        ))
    }
}

pub(super) async fn read(
    State(state): State<AppState>,
    Path((project_id, kind)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    let key = catalog_setting_key(&project_id, &kind).ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_INDEX_CATALOG_KEY",
            "Unsupported index catalog key".into(),
        )
    })?;
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_CATALOG_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;
    let row = state
        .db
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $2 THEN value ELSE NULL END, octet_length(value) > $2 FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key, &8_388_608_i32],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INDEX_CATALOG_READ_FAILED",
                "Unable to read AI index catalog".into(),
            )
        })?;
    let value = match row {
        None => None,
        Some(row) if row.get::<_, bool>(1) => {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "INDEX_CATALOG_TOO_LARGE",
                "Index catalog exceeds the read size limit".into(),
            ));
        }
        Some(row) => row.get::<_, Option<String>>(0),
    };
    Ok(Json(json!({ "projectId": project_id, "value": value })))
}

pub(super) async fn read_pair(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if !state.index_catalog_pair_enabled {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_CATALOG_PAIR_DISABLED",
            "AI index catalog pair reads are disabled".into(),
        ));
    }
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_CATALOG_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;
    let summary_key = catalog_setting_key(&project_id, "summary").ok_or_else(|| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INDEX_CATALOG_PAIR_READ_FAILED",
            "Invalid summary key".into(),
        )
    })?;
    let full_key = catalog_setting_key(&project_id, "full").ok_or_else(|| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INDEX_CATALOG_PAIR_READ_FAILED",
            "Invalid full key".into(),
        )
    })?;
    let row = state.db.query_one(
        "SELECT CASE WHEN octet_length(summary.value) <= $4 THEN summary.value ELSE NULL END, CASE WHEN octet_length(full_catalog.value) <= $4 THEN full_catalog.value ELSE NULL END, marker.created_order::text, COALESCE(octet_length(summary.value) > $4, FALSE), COALESCE(octet_length(full_catalog.value) > $4, FALSE) FROM (SELECT $1::text AS project_id) scope LEFT JOIN public.settings summary ON summary.key = $2 LEFT JOIN public.settings full_catalog ON full_catalog.key = $3 LEFT JOIN public.enterprise_ai_index_job_catalog_watermark marker ON marker.project_id = scope.project_id",
        &[&project_id, &summary_key, &full_key, &(MAX_CATALOG_BYTES as i32)],
    ).await.map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "INDEX_CATALOG_PAIR_READ_FAILED", "Unable to read AI catalog pair".into()))?;
    let summary: Option<String> = row.get(0);
    let full: Option<String> = row.get(1);
    let created_order: Option<String> = row.get(2);
    if row.get::<_, bool>(3) || row.get::<_, bool>(4) {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INDEX_CATALOG_TOO_LARGE",
            "Index catalog exceeds the read size limit".into(),
        ));
    }
    let (Some(summary), Some(full)) = (summary, full) else {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "INDEX_CATALOG_PAIR_MISSING",
            "AI catalog pair is incomplete".into(),
        ));
    };
    if summary.len() > MAX_CATALOG_BYTES || full.len() > MAX_CATALOG_BYTES {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INDEX_CATALOG_TOO_LARGE",
            "Index catalog exceeds the read size limit".into(),
        ));
    }
    let summary_value = validate_catalog("summary", &summary).map_err(|_| {
        ApiError(
            StatusCode::CONFLICT,
            "INDEX_CATALOG_PAIR_INCONSISTENT",
            "AI catalog pair is malformed or inconsistent".into(),
        )
    })?;
    let full_value = validate_catalog("full", &full).map_err(|_| {
        ApiError(
            StatusCode::CONFLICT,
            "INDEX_CATALOG_PAIR_INCONSISTENT",
            "AI catalog pair is malformed or inconsistent".into(),
        )
    })?;
    let chunks = full_value["chunks"].as_array().ok_or_else(|| {
        ApiError(
            StatusCode::CONFLICT,
            "INDEX_CATALOG_PAIR_INCONSISTENT",
            "AI catalog pair is inconsistent".into(),
        )
    })?;
    if summary_value["generatedAt"] != full_value["generatedAt"]
        || summary_value["repositoryIds"] != full_value["repositoryIds"]
        || summary_value["chunkCount"].as_u64() != u64::try_from(chunks.len()).ok()
    {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "INDEX_CATALOG_PAIR_INCONSISTENT",
            "AI catalog pair is inconsistent".into(),
        ));
    }
    Ok(Json(
        json!({ "projectId": project_id, "summary": summary, "full": full, "createdOrder": created_order }),
    ))
}

pub(super) async fn write(
    State(state): State<AppState>,
    Path((project_id, kind)): Path<(String, String)>,
    headers: HeaderMap,
    Json(request): Json<CatalogWriteRequest>,
) -> Result<StatusCode, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    let key = catalog_setting_key(&project_id, &kind).ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_INDEX_CATALOG_KEY",
            "Unsupported index catalog key".into(),
        )
    })?;
    validate_catalog(&kind, &request.value)?;
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    writer
        .execute(
            "INSERT INTO public.settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&key, &request.value],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INDEX_CATALOG_WRITE_FAILED",
                "Unable to save AI index catalog".into(),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_only_the_two_exact_project_scoped_settings() {
        assert_eq!(
            catalog_setting_key("project-a", "summary"),
            Some("aiAnalysisIndexCatalog:project-a".into())
        );
        assert_eq!(
            catalog_setting_key("project-a", "full"),
            Some("aiAnalysisIndexCatalogFull:project-a".into())
        );
        assert_eq!(catalog_setting_key("project-a", "other"), None);
    }

    #[test]
    fn accepts_current_summary_and_full_catalog_shapes() {
        let summary: Value = serde_json::from_str(
            r#"{"generatedAt":"2026-12-19T00:00:00.000Z","repositoryIds":["fixture"],"chunkCount":1}"#,
        )
        .unwrap();
        let full: Value = serde_json::from_str(
            r#"{"generatedAt":"2026-12-19T00:00:00.000Z","repositoryIds":["fixture"],"chunks":[{"filePath":"src/a.ts","content":"fixture","chunkIndex":0,"repositoryId":"fixture","tokens":["fixture"]}]}"#,
        )
        .unwrap();
        assert!(valid_summary(&summary));
        assert!(valid_full_catalog(&full));
    }

    #[test]
    fn rejects_malformed_catalog_contracts() {
        for raw in [
            r#"{"generatedAt":"2026-12-19T00:00:00.000Z","repositoryIds":[1],"chunkCount":1}"#,
            r#"{"generatedAt":"","repositoryIds":[],"chunkCount":-1}"#,
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert!(!valid_summary(&value));
        }
        let missing_tokens: Value = serde_json::from_str(
            r#"{"generatedAt":"2026-12-19T00:00:00.000Z","repositoryIds":[],"chunks":[{"filePath":"a","content":"b","chunkIndex":0}]}"#,
        )
        .unwrap();
        assert!(!valid_full_catalog(&missing_tokens));
        let foreign_repository: Value = serde_json::from_str(
            r#"{"generatedAt":"2026-12-19T00:00:00.000Z","repositoryIds":["allowed"],"chunks":[{"filePath":"a","content":"b","chunkIndex":0,"repositoryId":"foreign","tokens":[]}] }"#,
        )
        .unwrap();
        assert!(!valid_full_catalog(&foreign_repository));
    }
}
