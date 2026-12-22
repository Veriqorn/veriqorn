use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_CHUNKS: usize = 4096;
const MAX_HINTS: usize = 256;
const MAX_FIELD_BYTES: usize = 16 * 1024;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RetrievalSymbolHintRequest {
    project_id: String,
    chunks: Vec<RetrievalSymbolChunk>,
    hints: Vec<String>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalSymbolChunk {
    file_path: String,
    content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RetrievalSymbolHintEntry {
    file_path: String,
    bonus: u32,
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty() && project_id.len() <= 64 && !project_id.contains(':')
}

pub(crate) fn symbol_hint_bonus(content: &str, hints: &[String]) -> u32 {
    (hints
        .iter()
        .filter(|hint| content.contains(hint.as_str()))
        .count()
        * 3) as u32
}

fn request_within_limits(request: &RetrievalSymbolHintRequest) -> bool {
    request.chunks.len() <= MAX_CHUNKS
        && request.hints.len() <= MAX_HINTS
        && request.chunks.iter().all(|chunk| {
            chunk.file_path.len() <= MAX_FIELD_BYTES && chunk.content.len() <= MAX_FIELD_BYTES
        })
        && request
            .hints
            .iter()
            .all(|hint| hint.len() <= MAX_FIELD_BYTES)
}

pub(super) async fn score(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<RetrievalSymbolHintRequest>,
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
    if !request_within_limits(&request) {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "RETRIEVAL_SYMBOL_HINTS_TOO_LARGE",
            "Retrieval symbol hint request exceeds its size limit".into(),
        ));
    }
    let entries = request
        .chunks
        .iter()
        .map(|chunk| RetrievalSymbolHintEntry {
            file_path: chunk.file_path.clone(),
            bonus: symbol_hint_bonus(&chunk.content, &request.hints),
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({ "projectId": project_id, "entries": entries })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_case_sensitive_content_substrings_and_duplicate_or_empty_hints() {
        let hints = vec!["renew".into(), "renew".into(), "".into(), "RENEW".into()];
        assert_eq!(symbol_hint_bonus("renewProjectSession()", &hints), 9);
        assert_eq!(symbol_hint_bonus("Файл", &["айл".into()]), 3);
        assert_eq!(symbol_hint_bonus("other", &["RENEW".into()]), 0);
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
        let entry = RetrievalSymbolHintEntry {
            file_path: "src/auth.ts".into(),
            bonus: 3,
        };
        assert_eq!(
            serde_json::to_value(entry).unwrap(),
            json!({ "filePath": "src/auth.ts", "bonus": 3 })
        );
    }

    #[test]
    fn rejects_oversized_fields_and_batches() {
        let request = RetrievalSymbolHintRequest {
            project_id: "project-a".into(),
            chunks: vec![RetrievalSymbolChunk {
                file_path: "src/a.ts".into(),
                content: "x".repeat(MAX_FIELD_BYTES + 1),
            }],
            hints: vec![],
        };
        assert!(!request_within_limits(&request));
        let request = RetrievalSymbolHintRequest {
            project_id: "project-a".into(),
            chunks: vec![
                RetrievalSymbolChunk {
                    file_path: "src/a.ts".into(),
                    content: "x".into(),
                };
                MAX_CHUNKS + 1
            ],
            hints: vec![],
        };
        assert!(!request_within_limits(&request));
    }
}
