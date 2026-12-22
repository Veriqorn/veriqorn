use crate::{ApiError, ComputeState, require_internal_token};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct SplitRequest {
    content: String,
}

fn split_utf16(content: &str) -> Result<Vec<String>, ApiError> {
    let units: Vec<u16> = content.encode_utf16().collect();
    if units.len() <= 1600 {
        return Ok(vec![content.to_owned()]);
    }
    let mut chunks = Vec::new();
    let mut pos = 0;
    loop {
        let end = (pos + 1600).min(units.len());
        let chunk = String::from_utf16(&units[pos..end]).map_err(|_| {
            ApiError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNSUPPORTED_UTF16_BOUNDARY",
                "Chunk boundary splits a surrogate pair".into(),
            )
        })?;
        chunks.push(chunk);
        if end == units.len() {
            break;
        }
        pos = end - 160;
    }
    Ok(chunks)
}

pub(super) async fn split(
    State(state): State<ComputeState>,
    headers: HeaderMap,
    Json(request): Json<SplitRequest>,
) -> Result<Json<Vec<String>>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if request.content.len() > 256 * 1024 {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "CONTENT_TOO_LARGE",
            "Content exceeds limit".into(),
        ));
    }
    Ok(Json(split_utf16(&request.content)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, header},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    #[test]
    fn preserves_short_and_exact_limit() {
        for input in [String::new(), "hello😀".into(), "x".repeat(1600)] {
            assert_eq!(
                split_utf16(&input).unwrap_or_else(|_| panic!("unexpected error")),
                vec![input]
            );
        }
    }

    #[test]
    fn overlaps_and_handles_safe_unicode() {
        let input = format!("{}😀{}", "a".repeat(1598), "b".repeat(1500));
        let chunks = split_utf16(&input).unwrap_or_else(|_| panic!("unexpected error"));
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].encode_utf16().count(), 1600);
        assert_eq!(chunks[1].encode_utf16().count(), 1600);
        assert_eq!(
            chunks[0].encode_utf16().skip(1440).collect::<Vec<_>>(),
            chunks[1].encode_utf16().take(160).collect::<Vec<_>>()
        );
    }

    #[test]
    fn rejects_split_surrogate_at_end_or_start() {
        assert!(split_utf16(&format!("{}😀x", "a".repeat(1599))).is_err());
        assert!(split_utf16(&format!("{}😀{}", "a".repeat(1439), "b".repeat(400))).is_err());
    }

    #[tokio::test]
    async fn endpoint_checks_auth_and_body_limit() {
        let app = crate::sidecar::compute_routes().with_state(ComputeState {
            token: Arc::from("secret"),
        });
        let make_request = |auth: &str, body: String| {
            Request::builder()
                .method("POST")
                .uri("/internal/v1/ai/index-chunks")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, auth)
                .body(Body::from(body))
                .unwrap()
        };
        let response = app
            .clone()
            .oneshot(make_request("Bearer wrong", r#"{"content":"x"}"#.into()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .oneshot(make_request(
                "Bearer secret",
                format!("{{\"content\":\"{}\"}}", "x".repeat(256 * 1024)),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
