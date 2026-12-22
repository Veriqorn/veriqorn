use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const MAX_CHUNKS: usize = 16_384;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DocumentFrequencyRequest {
    project_id: String,
    chunks: Vec<Vec<String>>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct DocumentFrequencyEntry {
    pub(crate) token: String,
    pub(crate) count: u32,
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty() && project_id.len() <= 64 && !project_id.contains(':')
}

pub(crate) fn compute_document_frequency(chunks: &[Vec<String>]) -> Vec<DocumentFrequencyEntry> {
    let mut entries: Vec<DocumentFrequencyEntry> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for chunk in chunks {
        let mut seen: HashSet<&str> = HashSet::new();
        for token in chunk {
            if !seen.insert(token.as_str()) {
                continue;
            }
            if let Some(index) = positions.get(token.as_str()) {
                entries[*index].count += 1;
            } else {
                positions.insert(token.clone(), entries.len());
                entries.push(DocumentFrequencyEntry {
                    token: token.clone(),
                    count: 1,
                });
            }
        }
    }
    entries
}

pub(super) async fn compute_route(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<DocumentFrequencyRequest>,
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
            "PROJECT_MISMATCH",
            "Project does not match request body".into(),
        ));
    }
    if request.chunks.len() > MAX_CHUNKS {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INDEX_DOC_FREQUENCY_TOO_LARGE",
            "Too many chunks in document frequency request".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "INDEX_DOC_FREQUENCY_BUSY",
            "Rust compute capacity is busy".into(),
        )
    })?;
    Ok(Json(json!({
        "projectId": project_id,
        "entries": compute_document_frequency(&request.chunks),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_unique_tokens_per_chunk_and_preserves_first_seen_order() {
        let chunks = vec![
            vec!["alpha".into(), "alpha".into(), "🚀".into(), "".into()],
            vec![],
            vec!["alpha".into(), "beta".into(), "🚀".into()],
        ];
        assert_eq!(
            compute_document_frequency(&chunks),
            vec![
                DocumentFrequencyEntry {
                    token: "alpha".into(),
                    count: 2,
                },
                DocumentFrequencyEntry {
                    token: "🚀".into(),
                    count: 2,
                },
                DocumentFrequencyEntry {
                    token: "".into(),
                    count: 1,
                },
                DocumentFrequencyEntry {
                    token: "beta".into(),
                    count: 1,
                },
            ]
        );
    }

    #[test]
    fn validates_scoped_project_ids() {
        assert!(valid_project_id("project-a"));
        assert!(!valid_project_id(""));
        assert!(!valid_project_id("bad:project"));
        assert!(!valid_project_id(&"x".repeat(65)));
    }
}
