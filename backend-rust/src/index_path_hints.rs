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
pub(super) struct PathHintRequest {
    project_id: String,
    file_paths: Vec<String>,
    hints: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PathHintEntry {
    file_path: String,
    bonus: u32,
}

fn valid_project_id(project_id: &str) -> bool {
    !project_id.is_empty() && project_id.len() <= 64 && !project_id.contains(':')
}

fn normalize_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .to_owned()
}

fn basename(path: &str) -> String {
    let normalized = normalize_path(path);
    normalized.rsplit('/').next().unwrap_or(path).to_owned()
}

pub(crate) fn matches_path(file_path: &str, hint: &str) -> bool {
    let path = normalize_path(file_path);
    let normalized = normalize_path(hint);
    normalized == path
        || normalized.ends_with(&format!("/{path}"))
        || path.ends_with(&format!("/{normalized}"))
}

pub(crate) fn path_hint_bonus(file_path: &str, hints: &[String]) -> u32 {
    let file_basename = basename(file_path);
    (hints
        .iter()
        .filter(|hint| matches_path(file_path, hint) || file_basename == basename(hint))
        .count()
        * 15) as u32
}

pub(super) async fn score(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<PathHintRequest>,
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
    if request.file_paths.len() > MAX_FILE_PATHS || request.hints.len() > MAX_HINTS {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "INDEX_PATH_HINTS_TOO_LARGE",
            "Path hint request exceeds its size limit".into(),
        ));
    }
    let entries = request
        .file_paths
        .iter()
        .map(|file_path| PathHintEntry {
            file_path: file_path.clone(),
            bonus: path_hint_bonus(file_path, &request.hints),
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({ "projectId": project_id, "entries": entries })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_bun_path_normalization_and_adds_duplicate_hints_independently() {
        let hints = vec![
            "src/auth.ts".into(),
            "auth.ts".into(),
            "auth.ts".into(),
            "./src/auth.ts".into(),
            "".into(),
        ];
        assert_eq!(path_hint_bonus("src\\auth.ts", &hints), 60);
        assert_eq!(path_hint_bonus("docs/auth.ts", &hints), 60);
        assert_eq!(path_hint_bonus("src/profile.ts", &hints), 0);
        assert_eq!(path_hint_bonus("src/Файл.ts", &["Файл.ts".into()]), 15);
        assert_eq!(normalize_path("././src\\auth.ts"), "./src/auth.ts");
    }

    #[test]
    fn validates_project_ids() {
        assert!(valid_project_id("project-a"));
        assert!(!valid_project_id(""));
        assert!(!valid_project_id("bad:project"));
        assert!(!valid_project_id(&"x".repeat(65)));
    }
}
