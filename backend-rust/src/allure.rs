use super::{ApiError, ComputeState, constant_time_eq};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Input {
    filename: String,
    uuid: Value,
    name: Value,
    status: Value,
    fallback_uuid: String,
    identity_context: Option<IdentityContext>,
    label_candidates: Option<Vec<Option<LabelCandidate>>>,
    synthetic_labels: Option<SyntheticLabels>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyntheticLabels {
    test_case_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LabelCandidate {
    name: Value,
    value: Option<String>,
    is_string: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityContext {
    #[serde(default)]
    labels: Vec<IdentityLabel>,
    #[serde(default)]
    history_id: Value,
    #[serde(default)]
    full_name: Value,
}
#[derive(Deserialize)]
struct IdentityLabel {
    name: String,
    value: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Batch {
    project_id: String,
    inputs: Vec<Input>,
}

fn uuid_valid(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            14 => (b'1'..=b'5').contains(c),
            19 => matches!(c, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
            _ => c.is_ascii_hexdigit(),
        })
}
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_f64().is_some_and(|n| n != 0.0),
        Value::String(v) => !v.is_empty(),
        _ => true,
    }
}
fn transform(input: &Input) -> Value {
    let original = input.uuid.as_str().unwrap_or("");
    let valid = uuid_valid(original);
    let name = if truthy(&input.name) {
        input.name.clone()
    } else {
        Value::String(
            input
                .filename
                .replacen("-result.json", "", 1)
                .replacen(".json", "", 1),
        )
    };
    let status = if truthy(&input.status) {
        input.status.clone()
    } else {
        json!("unknown")
    };
    let mut result = json!({"filename": input.filename, "uuid": if valid { original } else { &input.fallback_uuid }, "name": name, "status": status});
    if let Some(candidates) = &input.label_candidates {
        let mut labels: Vec<Value> = candidates
            .iter()
            .flatten()
            .filter_map(|candidate| {
                let name = candidate.name.as_str()?.trim();
                let value = candidate.value.as_ref()?;
                if name.is_empty() || (candidate.is_string && value.trim().is_empty()) {
                    return None;
                }
                Some(json!({"name": name, "value": value}))
            })
            .collect();
        if let Some(synthetic) = &input.synthetic_labels {
            let contains = |labels: &[Value], expected: &str| {
                labels.iter().any(|label| {
                    label["name"]
                        .as_str()
                        .is_some_and(|name| name.to_lowercase() == expected)
                })
            };
            if !valid && !original.is_empty() && !contains(&labels, "allureuuid") {
                labels.push(json!({"name":"allureUuid", "value":original}));
            }
            if let Some(test_case_id) = &synthetic.test_case_id
                && !contains(&labels, "testcaseid")
            {
                labels.push(json!({"name":"testCaseId", "value":test_case_id}));
            }
        }
        result["labels"] = json!(labels);
    }
    if let Some(context) = &input.identity_context {
        let explicit = context
            .labels
            .iter()
            .find(|label| label.name.trim().to_lowercase() == "veriqorn.test.identity")
            .map(|label| label.value.trim())
            .filter(|value| !value.is_empty());
        let identity = explicit
            .or_else(|| {
                [&context.history_id, &context.full_name, &result["name"]]
                    .iter()
                    .filter_map(|value| value.as_str())
                    .map(str::trim)
                    .find(|value| !value.is_empty())
            })
            .unwrap_or("unnamed-test");
        result["testIdentity"] = json!(identity);
    }
    if !valid && !original.is_empty() {
        result["originalUuid"] = json!(original);
    }
    result
}
pub async fn normalize(
    State(state): State<ComputeState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(batch): Json<Batch>,
) -> Result<Json<Value>, ApiError> {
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
    if batch.project_id != project
        || batch.inputs.is_empty()
        || batch.inputs.len() > 64
        || batch.inputs.iter().any(|i| {
            !uuid_valid(&i.fallback_uuid)
                || [&i.uuid, &i.name, &i.status]
                    .iter()
                    .any(|v| v.is_array() || v.is_object())
        })
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_ALLURE_BATCH",
            "Invalid Allure batch".into(),
        ));
    }
    Ok(Json(
        json!({"projectId": project, "items": batch.inputs.iter().map(transform).collect::<Vec<_>>()}),
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scalar_uuid_and_truthiness() {
        let mut i = Input {
            filename: "a-result.json".into(),
            uuid: json!("bad"),
            name: json!(""),
            status: json!(false),
            fallback_uuid: "11111111-1111-4111-8111-111111111111".into(),
            identity_context: None,
            label_candidates: None,
            synthetic_labels: None,
        };
        let result = transform(&i);
        assert_eq!(result["uuid"], i.fallback_uuid);
        assert_eq!(result["originalUuid"], "bad");
        assert_eq!(result["name"], "a");
        assert_eq!(result["status"], "unknown");
        i.uuid = json!("AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA");
        i.name = json!(3);
        i.status = json!(true);
        let result = transform(&i);
        assert_eq!(result["uuid"], i.uuid);
        assert!(result.get("originalUuid").is_none());
        assert_eq!(result["name"], 3);
        assert_eq!(result["status"], true);
        assert!(!uuid_valid("aaaaaaaa-aaaa-6aaa-8aaa-aaaaaaaaaaaa"));
        assert!(!uuid_valid("aaaaaaaaaaaa4aaa8aaaaaaaaaaaaaaa"));
    }

    #[test]
    fn identity_prefers_first_label_then_ordered_fallbacks() {
        let mut input: Input = serde_json::from_value(json!({
            "filename": "file-result.json", "uuid": null, "name": "", "status": null,
            "fallbackUuid": "11111111-1111-4111-8111-111111111111",
            "identityContext": {"labels":[{"name":" VERIQORN.TEST.IDENTITY ", "value":" chosen "}, {"name":"veriqorn.test.identity", "value":"later"}], "historyId":" history ", "fullName":" full "}
        })).unwrap();
        assert_eq!(transform(&input)["testIdentity"], "chosen");
        let context = input.identity_context.as_mut().unwrap();
        context.labels[0].value = " ".into();
        assert_eq!(transform(&input)["testIdentity"], "history");
        let context = input.identity_context.as_mut().unwrap();
        context.history_id = json!(" ");
        assert_eq!(transform(&input)["testIdentity"], "full");
        input.identity_context.as_mut().unwrap().full_name = Value::Null;
        assert_eq!(transform(&input)["testIdentity"], "file");
        input.name = json!(" ");
        assert_eq!(transform(&input)["testIdentity"], "unnamed-test");
        input.identity_context = None;
        assert!(transform(&input).get("testIdentity").is_none());
    }

    #[test]
    fn filters_label_candidates_without_reserializing_values() {
        let input: Input = serde_json::from_value(json!({
            "filename": "a-result.json", "uuid": null, "name": "", "status": null,
            "fallbackUuid": "11111111-1111-4111-8111-111111111111",
            "labelCandidates": [null, {"name":" suite ", "value":"{\"z\":1,\"a\":2}", "isString":false},
              {"name":" ", "value":"x", "isString":true}, {"name":"x", "value":"  ", "isString":true},
              {"name":"zero", "value":"0", "isString":false}, {"name":"missing", "value":null, "isString":false}]
        })).unwrap();
        assert_eq!(
            transform(&input)["labels"],
            json!([{"name":"suite", "value":"{\"z\":1,\"a\":2}"}, {"name":"zero","value":"0"}])
        );
    }

    #[test]
    fn synthetic_labels_keep_order_and_respect_case_insensitive_existing_names() {
        let mut input: Input = serde_json::from_value(json!({
            "filename":"a-result.json", "uuid":"bad", "name":"test", "status":"passed",
            "fallbackUuid":"11111111-1111-4111-8111-111111111111", "labelCandidates":[],
            "syntheticLabels":{"testCaseId":"42","sourceUuid":"bad"}
        }))
        .unwrap();
        assert_eq!(
            transform(&input)["labels"],
            json!([{"name":"allureUuid","value":"bad"},{"name":"testCaseId","value":"42"}])
        );
        input.label_candidates = Some(vec![
            Some(LabelCandidate {
                name: json!("ALLUREUUID"),
                value: Some("old".into()),
                is_string: true,
            }),
            Some(LabelCandidate {
                name: json!("TESTCASEID"),
                value: Some("99".into()),
                is_string: true,
            }),
        ]);
        assert_eq!(
            transform(&input)["labels"],
            json!([{"name":"ALLUREUUID","value":"old"},{"name":"TESTCASEID","value":"99"}])
        );
    }
}
