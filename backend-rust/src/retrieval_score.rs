use super::{ApiError, ComputeState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    project_id: String,
    top_k: usize,
    terms: Vec<Term>,
    chunks: Vec<Chunk>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Term {
    token: String,
    idf_bits: String,
}
#[derive(Deserialize)]
struct Chunk {
    tokens: Vec<String>,
    boost: u32,
}

fn bits(value: &str) -> Option<f64> {
    if value.len() != 16 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = f64::from_bits(u64::from_str_radix(value, 16).ok()?);
    (n.is_finite() && n >= 0.0).then_some(n)
}

/// Ranks chunks, given as their tokens and a fixed boost, against the query
/// `terms` with their inverse document frequency. Answers the index and the
/// score of the best `top_k` chunks, or `None` when a score is not finite.
pub(crate) fn rank<'a>(
    terms: &[(&str, f64)],
    chunks: impl Iterator<Item = (&'a [String], f64)>,
    top_k: usize,
) -> Option<Vec<(usize, f64)>> {
    let mut scores = Vec::new();
    for (index, (tokens, boost)) in chunks.enumerate() {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for token in tokens {
            *counts.entry(token).or_default() += 1;
        }
        let mut score = 0.0;
        for (token, idf) in terms {
            let tf = *counts.get(token).unwrap_or(&0) as f64;
            if tf > 0.0 {
                score += tf / (tf + 1.2) * idf;
            }
        }
        score += boost;
        if !score.is_finite() {
            return None;
        }
        if score > 0.0 {
            scores.push((index, score));
        }
    }
    scores.sort_by(|a, b| b.1.total_cmp(&a.1));
    scores.truncate(top_k);
    Some(scores)
}

pub async fn score(
    State(state): State<ComputeState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let invalid = || {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_RETRIEVAL_SCORE",
            "Invalid retrieval scoring input".into(),
        )
    };
    if project.is_empty()
        || project.len() > 64
        || request.project_id != project
        || request.top_k == 0
        || request.top_k > 50
        || request.terms.is_empty()
        || request.terms.len() > 4096
        || request.chunks.len() > 100_000
        || request.chunks.len().saturating_mul(request.terms.len()) > 1_000_000
    {
        return Err(invalid());
    }
    let terms: Vec<_> = request
        .terms
        .iter()
        .map(|t| bits(&t.idf_bits).map(|idf| (t.token.as_str(), idf)))
        .collect::<Option<_>>()
        .ok_or_else(invalid)?;
    let chunks = request
        .chunks
        .iter()
        .map(|chunk| (chunk.tokens.as_slice(), f64::from(chunk.boost)));
    let scores = rank(&terms, chunks, request.top_k).ok_or_else(invalid)?;
    let maximum = scores.first().map_or(1.0, |row| row.1);
    let rows: Vec<Value> = scores
        .into_iter()
        .map(|(index, score)| {
            json!({
                "index":index, "scoreBits":format!("{:016x}",score.to_bits()),
                "relevanceBits":format!("{:016x}",(score / maximum).min(1.0).to_bits())
            })
        })
        .collect();
    Ok(Json(json!({"projectId": project, "rows": rows})))
}

#[cfg(test)]
mod tests {
    use super::{ComputeState, HeaderMap, Json, Path, Request, State, StatusCode, bits, score};
    use serde_json::json;
    use std::sync::Arc;
    #[test]
    fn retains_exact_idf_bits_and_rejects_invalid_values() {
        assert_eq!(
            bits("3fef62f40794a7b9").unwrap().to_bits(),
            0x3fef62f40794a7b9
        );
        assert!(bits("7ff0000000000000").is_none());
        assert!(bits("3fef62f40794a7bg").is_none());
        assert!(bits("123").is_none());
    }

    #[tokio::test]
    async fn rejects_non_finite_accumulated_score() {
        let request: Request = serde_json::from_value(json!({
            "projectId": "project-a", "topK": 1,
            "terms": [
                {"token":"a", "idfBits":"7fefffffffffffff"},
                {"token":"a", "idfBits":"7fefffffffffffff"},
                {"token":"a", "idfBits":"7fefffffffffffff"}
            ],
            "chunks": [{"tokens":["a"], "boost":0}]
        }))
        .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer test-token".parse().unwrap());
        match score(
            State(ComputeState {
                token: Arc::from("test-token"),
            }),
            Path("project-a".into()),
            headers,
            Json(request),
        )
        .await
        {
            Err(error) => {
                assert_eq!(error.0, StatusCode::BAD_REQUEST);
                assert_eq!(error.1, "INVALID_RETRIEVAL_SCORE");
            }
            Ok(_) => panic!("non-finite score must be rejected"),
        }
    }
}
