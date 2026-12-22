use super::{ApiError, ComputeState, constant_time_eq, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceInput {
    run_id: String,
    evidence: Vec<Evidence>,
}

#[derive(Deserialize)]
pub(super) struct ProviderReply {
    content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptInput {
    pub(crate) project_id: String,
    pub(crate) test_run_id: u64,
    pub(crate) result_id: String,
    pub(crate) test_name: String,
    pub(crate) failure_message: String,
    pub(crate) stack_trace: String,
    pub(crate) evidence: Vec<PromptEvidence>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptEvidence {
    pub(crate) source: String,
    pub(crate) title: String,
    pub(crate) uri: String,
    pub(crate) snippet: Option<String>,
    pub(crate) relevance_score: f64,
}

fn prefix(value: &str, limit: usize) -> Option<&str> {
    let mut units = 0;
    for (index, c) in value.char_indices() {
        if units == limit {
            return Some(&value[..index]);
        }
        units += c.len_utf16();
        if units > limit {
            return None;
        }
    }
    Some(value)
}

pub(crate) fn prompt(input: &PromptInput) -> Option<String> {
    if input.evidence.len() > 1000
        || input.test_name.len() + input.failure_message.len() + input.stack_trace.len() > 262144
    {
        return None;
    }
    let mut rows = Vec::new();
    for (index, item) in input.evidence.iter().take(10).enumerate() {
        if item.source.len()
            + item.title.len()
            + item.uri.len()
            + item.snippet.as_ref().map_or(0, String::len)
            > 262144
        {
            return None;
        }
        let score = item.relevance_score;
        if !score.is_finite()
            || score.abs() > 1_000_000.0
            || (score == 0.0 && score.is_sign_negative())
        {
            return None;
        }
        let mut lines = vec![format!(
            "{}. [{}] {} ({:.2})",
            index + 1,
            item.source,
            item.title,
            score
        )];
        if !item.uri.is_empty() {
            lines.push(format!("   {}", item.uri));
        }
        if let Some(snippet) = &item.snippet
            && !snippet.is_empty()
        {
            lines.push(format!("   {}", prefix(snippet, 500)?));
        }
        rows.push(lines.join("\n"));
    }
    let mut sections = vec![format!("Test: {}", input.test_name)];
    if !input.failure_message.is_empty() {
        sections.push(format!(
            "Failure message: {}",
            prefix(&input.failure_message, 2000)?
        ));
    }
    if !input.stack_trace.is_empty() {
        sections.push(format!(
            "Stack trace:\n{}",
            prefix(&input.stack_trace, 4000)?
        ));
    }
    sections.push("Ranked evidence:".into());
    sections.push(if rows.is_empty() {
        "No ranked evidence found.".into()
    } else {
        rows.join("\n")
    });
    sections.push("Produce the JSON analysis now.".into());
    Some(sections.join("\n\n"))
}

pub(super) async fn build_prompt(
    State(state): State<ComputeState>,
    Path((project, run, result)): Path<(String, u64, String)>,
    headers: HeaderMap,
    Json(input): Json<PromptInput>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project.is_empty()
        || project.len() > 64
        || project.trim() != project
        || project != input.project_id
        || run == 0
        || run != input.test_run_id
        || result.is_empty()
        || result.trim() != result
        || result != input.result_id
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROMPT_SCOPE",
            "Invalid project scope".into(),
        ));
    }
    Ok(Json(
        json!({"projectId": project, "testRunId": run, "resultId": result, "prompt": prompt(&input)}),
    ))
}

fn ecmascript_whitespace(c: char) -> bool {
    matches!(c, '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}'..='\u{2029}' | '\u{202f}' |
        '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn scalar_cause(value: &Value) -> Option<String> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Null => Some("null".into()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                return (-MAX_SAFE..=MAX_SAFE)
                    .contains(&integer)
                    .then(|| integer.to_string());
            }
            if let Some(integer) = number.as_u64() {
                return (integer <= MAX_SAFE as u64).then(|| integer.to_string());
            }
            number
                .as_f64()
                .filter(|value| *value == 0.0 && value.is_sign_negative())
                .map(|_| "0".into())
        }
        _ => None,
    }
}

fn parse_reply(content: &str) -> Option<Value> {
    if content.len() > 2 * 1024 * 1024 {
        return None;
    }
    if !content.contains(['{', '}']) {
        let trimmed = content.trim_matches(ecmascript_whitespace);
        let mut units = 0;
        let mut end = 0;
        for (index, c) in trimmed.char_indices() {
            if units == 280 {
                break;
            }
            let next = units + c.len_utf16();
            if next > 280 {
                return None;
            }
            units = next;
            end = index + c.len_utf8();
        }
        return Some(json!({
            "summary": &trimmed[..end],
            "likelyRootCauses": [],
            "confidence": null
        }));
    }
    let first_brace = content.find('{')?;
    let last_brace = content.rfind('}')?;
    let object: Value = serde_json::from_str(content.get(first_brace..=last_brace)?).ok()?;
    let object = object.as_object()?;
    let summary = object
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let causes = object
        .get("likelyRootCauses")
        .and_then(Value::as_array)
        .or_else(|| object.get("rootCauses").and_then(Value::as_array));
    let mut likely_root_causes = Vec::new();
    if let Some(causes) = causes {
        for cause in causes {
            let cause = scalar_cause(cause)?;
            if !cause.is_empty() {
                likely_root_causes.push(cause);
            }
        }
    }
    let confidence = object.get("confidence").filter(|value| value.is_number());
    Some(
        json!({"summary": summary, "likelyRootCauses": likely_root_causes, "confidence": confidence}),
    )
}

#[cfg(test)]
mod parse_reply_tests {
    use super::{PromptInput, parse_reply, prompt};
    use serde_json::json;

    #[test]
    fn prompt_matches_sections_and_rejects_ambiguous_values() {
        let mut input: PromptInput = serde_json::from_value(json!({"projectId":"p","testRunId":1,"resultId":"r","testName":"case","failureMessage":"failed","stackTrace":"stack","evidence":[{"source":"trace","title":"frame","uri":"uri","snippet":"snippet","relevanceScore":1}]})).unwrap();
        assert_eq!(
            prompt(&input).as_deref(),
            Some(
                "Test: case\n\nFailure message: failed\n\nStack trace:\nstack\n\nRanked evidence:\n\n1. [trace] frame (1.00)\n   uri\n   snippet\n\nProduce the JSON analysis now."
            )
        );
        input.evidence[0].relevance_score = 0.89;
        assert!(prompt(&input).unwrap().contains("(0.89)"));
        input.evidence[0].relevance_score = 1_000_001.0;
        assert!(prompt(&input).is_none());
        input.evidence.clear();
        input.failure_message = format!("{}🚀", "x".repeat(1999));
        assert!(prompt(&input).is_none());
    }

    #[test]
    fn ascii_plain_text_and_size_boundary() {
        let expected =
            |summary: &str| json!({"summary":summary,"likelyRootCauses":[],"confidence":null});
        assert_eq!(parse_reply(" \t\n\u{000b}\u{000c}\r"), Some(expected("")));
        assert_eq!(parse_reply(" \tplain text\n"), Some(expected("plain text")));
        assert_eq!(
            parse_reply(&format!("  {}  ", "x".repeat(281))),
            Some(expected(&"x".repeat(280)))
        );
        assert_eq!(
            parse_reply(&"x".repeat(2 * 1024 * 1024)),
            Some(expected(&"x".repeat(280)))
        );
        assert!(parse_reply(&"x".repeat(2 * 1024 * 1024 + 1)).is_none());
        for input in ["text {", "text }", "{bad}", "{\"likelyRootCauses\":[{}]}"] {
            assert!(parse_reply(input).is_none());
        }
    }

    #[test]
    fn coerces_supported_scalar_causes_and_rejects_ambiguous_values() {
        assert_eq!(
            parse_reply(
                r#"{"summary":"sample","likelyRootCauses":["", "text", null, true, false, 0, -0, -0.0, 9007199254740991, -9007199254740991]}"#
            ),
            Some(
                json!({"summary":"sample","likelyRootCauses":["text","null","true","false","0","0","0","9007199254740991","-9007199254740991"],"confidence":null})
            )
        );
        for item in [
            "0.5",
            "0.0",
            "1.0",
            "1e0",
            "1e+21",
            "9007199254740992",
            "-9007199254740992",
            "{}",
            "[]",
        ] {
            assert!(
                parse_reply(&format!(r#"{{"likelyRootCauses":[{item}]}}"#)).is_none(),
                "{item}"
            );
        }
    }

    #[test]
    fn unicode_trim_and_utf16_boundary() {
        let expected =
            |summary: &str| json!({"summary":summary,"likelyRootCauses":[],"confidence":null});
        assert_eq!(
            parse_reply("\u{feff}\u{00a0}ошибка 🚀\u{3000}"),
            Some(expected("ошибка 🚀"))
        );
        assert_eq!(
            parse_reply(&format!("{}🚀!", "x".repeat(278))),
            Some(expected(&format!("{}🚀", "x".repeat(278))))
        );
        assert!(parse_reply(&format!("{}🚀", "x".repeat(279))).is_none());
        assert_eq!(
            parse_reply(&format!("{}🚀", "x".repeat(280))),
            Some(expected(&"x".repeat(280)))
        );
        assert_eq!(
            parse_reply("\u{0085}text\u{0085}"),
            Some(expected("\u{0085}text\u{0085}"))
        );
    }
}

pub(super) async fn parse_provider_reply(
    State(state): State<ComputeState>,
    headers: HeaderMap,
    Json(input): Json<ProviderReply>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    Ok(Json(json!({"analysis": parse_reply(&input.content)})))
}

#[derive(Deserialize)]
pub(crate) struct Evidence {
    pub(crate) title: String,
    pub(crate) source: String,
}

fn title_without_extension(title: &str) -> &str {
    let basename = title
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(title);
    match basename.rsplit_once('.') {
        Some((base, suffix))
            if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
        {
            base
        }
        _ => basename,
    }
}

fn describe_evidence(evidence: &Evidence) -> String {
    let title = &evidence.title;
    match evidence.source.as_str() {
        "trace" => format!("Stack trace frames point to {title}."),
        "logs" => format!("Failure logs suggest instability around {title}."),
        "history" => format!("Historical executions indicate recurring failures near {title}."),
        "sentry" | "kibana" | "grafana" => {
            format!("External {} evidence indicates {title}.", evidence.source)
        }
        _ => format!(
            "Potential issue localized near {}.",
            title_without_extension(title)
        ),
    }
}

/// The summary and the likely causes that the evidence shows without a model.
pub(crate) fn synthesis(run_id: &str, evidence: &[Evidence]) -> (String, Vec<String>) {
    if evidence.is_empty() {
        return (
            "No ranked evidence found for this failure context.".to_owned(),
            vec![
                "Insufficient indexed evidence for deterministic hypothesis generation.".to_owned(),
            ],
        );
    }
    let count = evidence.len();
    let summary = format!(
        "Likely failure area identified from {count} ranked evidence item(s) for run {run_id}."
    );
    let causes = evidence
        .iter()
        .take(5)
        .enumerate()
        .map(|(index, evidence)| format!("{}. {}", index + 1, describe_evidence(evidence)))
        .collect();
    (summary, causes)
}

pub async fn synthesize(
    State(state): State<ComputeState>,
    headers: HeaderMap,
    Json(input): Json<EvidenceInput>,
) -> Result<Json<Value>, ApiError> {
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ));
    }
    if input.run_id.len() > 32
        || !input.run_id.parse::<f64>().is_ok_and(|id| id.is_finite())
        || input.evidence.len() > 50
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_FAILURE_EVIDENCE",
            "Invalid failure evidence".into(),
        ));
    }
    let (summary, causes) = synthesis(&input.run_id, &input.evidence);
    Ok(Json(
        json!({"runId": input.run_id, "summary": summary, "likelyRootCauses": causes}),
    ))
}
