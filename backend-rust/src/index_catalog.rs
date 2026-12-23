use serde_json::Value;

pub(super) const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;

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

pub(super) fn validate_catalog(kind: &str, raw: &str) -> bool {
    if raw.len() > MAX_CATALOG_BYTES {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    match kind {
        "summary" => valid_summary(&value),
        "full" => valid_full_catalog(&value),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
