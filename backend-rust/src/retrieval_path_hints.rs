use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_FILE_PATHS: usize = 4096;
const MAX_HINTS: usize = 256;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RetrievalPathHintRequest {
    project_id: String,
    file_paths: Vec<String>,
    hints: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalPathHintEntry {
    file_path: String,
    boost: u32,
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty() && project_id.len() <= 64 && !project_id.contains(':')
}

pub(crate) fn path_hint_boost(file_path: &str, hints: &[String]) -> u32 {
    (hints
        .iter()
        .filter(|hint| file_path.contains(hint.as_str()))
        .count()
        * 2) as u32
}

pub(super) async fn score(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<RetrievalPathHintRequest>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if !valid_project_id(&project_id) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    if request.project_id != project_id {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "PROJECT_ID_MISMATCH",
            "Project mismatch".into(),
        ));
    }
    if request.file_paths.len() > MAX_FILE_PATHS || request.hints.len() > MAX_HINTS {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "RETRIEVAL_PATH_HINTS_TOO_LARGE",
            "Retrieval path hint request exceeds its size limit".into(),
        ));
    }
    let entries = request
        .file_paths
        .iter()
        .map(|file_path| RetrievalPathHintEntry {
            file_path: file_path.clone(),
            boost: path_hint_boost(file_path, &request.hints),
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({ "projectId": project_id, "entries": entries })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_case_sensitive_substrings_and_duplicate_or_empty_hints() {
        let hints = vec!["auth".into(), "auth".into(), "".into(), "Auth".into()];
        assert_eq!(path_hint_boost("src/auth.ts", &hints), 6);
        assert_eq!(path_hint_boost("src/Файл.ts", &["Файл".into()]), 2);
        assert_eq!(path_hint_boost("src/other.ts", &["AUTH".into()]), 0);
    }

    #[test]
    fn validates_project_ids() {
        assert!(valid_project_id("project-a"));
        assert!(!valid_project_id(""));
        assert!(!valid_project_id("bad:project"));
        assert!(!valid_project_id(&"x".repeat(65)));
    }

    #[test]
    fn serializes_the_camel_case_receipt_fields() {
        let entry = RetrievalPathHintEntry {
            file_path: "src/auth.ts".into(),
            boost: 2,
        };
        assert_eq!(
            serde_json::to_value(entry).unwrap(),
            json!({ "filePath": "src/auth.ts", "boost": 2 })
        );
    }
}
