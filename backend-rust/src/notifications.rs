use super::{ApiError, AppState, ComputeState, constant_time_eq};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
};
use serde::Deserialize;
use serde_json::Value;
use tokio_postgres::{Error, GenericClient};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Filters {
    limit: i64,
    status: Option<String>,
    run_id: Option<i32>,
}

pub async fn list_history(
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(filters): Query<Filters>,
    headers: HeaderMap,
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
    if filters.limit < 1 || filters.limit > i32::MAX as i64 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_LIMIT",
            "Invalid limit".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let history = read_history(
        &*state.db,
        &project,
        &filters.status,
        &filters.run_id,
        filters.limit,
    )
    .await
    .map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Unable to read notification history".into(),
        )
    })?;
    Ok(Json(Value::Array(history)))
}

pub(crate) async fn read_history(
    db: &(impl GenericClient + Sync),
    project: &str,
    status: &Option<String>,
    run_id: &Option<i32>,
    limit: i64,
) -> Result<Vec<Value>, Error> {
    let rows = db.query(r#"
        SELECT jsonb_build_object(
            'id', id, 'projectId', "projectId", 'event', event,
            'destinationId', "destinationId", 'destinationType', "destinationType", 'status', status,
            'attempt', attempt, 'dedupeKey', "dedupeKey", 'runId', "runId", 'responseCode', "responseCode",
            'requestPayload', "requestPayload", 'responseBody', "responseBody", 'errorMessage', "errorMessage",
            'triggeredBy', "triggeredBy", 'deliveredAt', "deliveredAt", 'createdAt', "createdAt"
        ) AS payload FROM notification_delivery
        WHERE "projectId" = $1 AND ($2::text IS NULL OR status = $2)
          AND ($3::integer IS NULL OR "runId" = $3)
        ORDER BY "createdAt" DESC, id DESC LIMIT $4
    "#, &[&project, status, run_id, &limit]).await?;
    Ok(rows.into_iter().map(|row| row.get("payload")).collect())
}

pub async fn create_delivery(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Result<StatusCode, ApiError> {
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
    if input.get("projectId").and_then(Value::as_str) != Some(project.as_str()) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT",
            "Project does not match".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    insert_delivery(&**writer, &project, &input)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to save notification delivery".into(),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn insert_delivery(
    db: &(impl GenericClient + Sync),
    project: &str,
    input: &Value,
) -> Result<(), Error> {
    db.execute(r#"
        INSERT INTO notification_delivery ("projectId", event, "destinationId", "destinationType", status,
            attempt, "dedupeKey", "runId", "responseCode", "requestPayload", "responseBody", "errorMessage", "triggeredBy", "deliveredAt")
        VALUES ($2, ($1::jsonb)->>'event', ($1::jsonb)->>'destinationId', ($1::jsonb)->>'destinationType', ($1::jsonb)->>'status',
            COALESCE((($1::jsonb)->>'attempt')::integer, 1), ($1::jsonb)->>'dedupeKey', (($1::jsonb)->>'runId')::integer,
            (($1::jsonb)->>'responseCode')::integer, ($1::jsonb)->>'requestPayload', ($1::jsonb)->>'responseBody',
            ($1::jsonb)->>'errorMessage', COALESCE(($1::jsonb)->>'triggeredBy', 'run-completion'),
            (($1::jsonb)->>'deliveredAt')::timestamptz AT TIME ZONE (($1::jsonb)->>'timeZone'))
    "#, &[input, &project]).await?;
    Ok(())
}

fn authorize_rules(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    authorize_token(&state.token, headers)
}

fn authorize_token(token: &str, headers: &HeaderMap) -> Result<(), ApiError> {
    let expected = format!("Bearer {token}");
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "Internal authorization required".into(),
        ))
    }
}

pub async fn get_rules(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorize_rules(&state, &headers)?;
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let value = read_rules(&*state.db, &project).await.map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "Unable to read notification rules".into(),
        )
    })?;
    Ok(Json(
        serde_json::json!({"projectId": project, "value": value}),
    ))
}

pub(crate) async fn read_rules(
    db: &(impl GenericClient + Sync),
    project: &str,
) -> Result<Option<String>, Error> {
    let key = format!("notification:rules:{project}");
    let row = db
        .query_opt("SELECT value FROM settings WHERE key = $1", &[&key])
        .await?;
    Ok(row.map(|row| row.get(0)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RulesWrite {
    project_id: String,
    value: String,
}

pub async fn set_rules(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<RulesWrite>,
) -> Result<StatusCode, ApiError> {
    authorize_rules(&state, &headers)?;
    if input.project_id != project {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT",
            "Project does not match".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    write_rules(&**writer, &project, &input.value)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Unable to save notification rules".into(),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn write_rules(
    db: &(impl GenericClient + Sync),
    project: &str,
    value: &str,
) -> Result<(), Error> {
    let key = format!("notification:rules:{project}");
    db.execute(
        r#"INSERT INTO settings (key, value) VALUES ($1, $2)
           ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, "updatedAt" = now()"#,
        &[&key, &value],
    )
    .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRequest {
    project_id: String,
    events: Vec<String>,
    failed: f64,
    broken: f64,
}

/// Picks the event of a completed run from those that the rules want.
pub(crate) fn choose_event(events: &[String], failed: f64, broken: f64) -> Option<&'static str> {
    let specific = if broken > 0.0 {
        "run-broken"
    } else if failed > 0.0 {
        "run-failed"
    } else {
        "run-completion"
    };
    if specific != "run-completion" && events.iter().any(|event| event == specific) {
        return Some(specific);
    }
    if events.iter().any(|event| event == "run-completion") {
        return Some("run-completion");
    }
    None
}

pub async fn select_event(
    State(state): State<ComputeState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<EventRequest>,
) -> Result<Json<Value>, ApiError> {
    authorize_token(&state.token, &headers)?;
    if input.project_id != project
        || input.events.is_empty()
        || input
            .events
            .iter()
            .any(|event| !["run-broken", "run-failed", "run-completion"].contains(&event.as_str()))
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_EVENT_INPUT",
            "Invalid event input".into(),
        ));
    }
    Ok(Json(
        serde_json::json!({ "projectId": project, "event": choose_event(&input.events, input.failed, input.broken) }),
    ))
}

#[cfg(test)]
mod event_tests {
    use super::choose_event;
    fn events(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }
    #[test]
    fn preserves_priority_and_completion_fallback() {
        assert_eq!(
            choose_event(
                &events(&["run-broken", "run-failed", "run-completion"]),
                1.0,
                1.0
            ),
            Some("run-broken")
        );
        assert_eq!(choose_event(&events(&["run-failed"]), 1.0, 1.0), None);
        assert_eq!(
            choose_event(&events(&["run-failed", "run-completion"]), 1.0, 1.0),
            Some("run-completion")
        );
        assert_eq!(
            choose_event(&events(&["run-failed"]), 1.0, 0.0),
            Some("run-failed")
        );
        assert_eq!(choose_event(&events(&["run-failed"]), 0.0, 0.0), None);
        assert_eq!(
            choose_event(&events(&["run-completion"]), -1.0, 0.0),
            Some("run-completion")
        );
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageInput {
    pub(crate) project_id: String,
    pub(crate) event: String,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) passed: String,
    pub(crate) total: String,
    pub(crate) failed: String,
    pub(crate) broken: String,
    pub(crate) skipped: String,
    pub(crate) branch: Option<String>,
    pub(crate) environment: Option<String>,
}

/// The title and the text of a summary.
pub(crate) fn message_text(input: &MessageInput) -> Option<(String, String)> {
    let prefix = match input.event.as_str() {
        "run-failed" => "Test run failed",
        "run-broken" => "Test run has broken tests",
        "run-completion" => "Test run completed",
        _ => return None,
    };
    let title = format!("{prefix}: {}", input.name);
    let mut lines = vec![
        format!("Status: {}", input.status),
        format!("Passed: {}/{}", input.passed, input.total),
        format!("Failed: {}", input.failed),
        format!("Broken: {}", input.broken),
        format!("Skipped: {}", input.skipped),
    ];
    if let Some(branch) = input.branch.as_ref().filter(|value| !value.is_empty()) {
        lines.push(format!("Branch: {branch}"));
    }
    if let Some(environment) = input.environment.as_ref().filter(|value| !value.is_empty()) {
        lines.push(format!("Environment: {environment}"));
    }
    Some((title, lines.join("\n")))
}

pub async fn compose_message(
    State(state): State<ComputeState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<MessageInput>,
) -> Result<Json<Value>, ApiError> {
    authorize_token(&state.token, &headers)?;
    let (title, message) = validate_message(&project, &input)?;
    Ok(Json(
        serde_json::json!({"projectId": project, "event": input.event, "title": title, "message": message}),
    ))
}

fn validate_message(project: &str, input: &MessageInput) -> Result<(String, String), ApiError> {
    if project != input.project_id {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT",
            "Project does not match".into(),
        ));
    }
    message_text(input).ok_or_else(|| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_EVENT",
            "Invalid event".into(),
        )
    })
}

#[cfg(test)]
mod message_tests {
    use super::*;
    #[test]
    fn full_messages_cover_events_and_optional_values() {
        let mut input = MessageInput {
            project_id: "p".into(),
            event: "run-failed".into(),
            name: "Тест 測試".into(),
            status: "failed".into(),
            passed: "undefined".into(),
            total: "3".into(),
            failed: "-1".into(),
            broken: "0".into(),
            skipped: "null".into(),
            branch: Some("".into()),
            environment: Some("stage".into()),
        };
        let body = "Status: failed\nPassed: undefined/3\nFailed: -1\nBroken: 0\nSkipped: null\nEnvironment: stage";
        assert_eq!(
            message_text(&input),
            Some(("Test run failed: Тест 測試".into(), body.into()))
        );
        input.event = "run-broken".into();
        assert_eq!(
            message_text(&input).unwrap().0,
            "Test run has broken tests: Тест 測試"
        );
        input.event = "run-completion".into();
        input.branch = Some("main".into());
        input.environment = None;
        assert_eq!(message_text(&input).unwrap(), ("Test run completed: Тест 測試".into(), "Status: failed\nPassed: undefined/3\nFailed: -1\nBroken: 0\nSkipped: null\nBranch: main".into()));
        assert_eq!(
            validate_message("other-project", &input).err().unwrap().1,
            "INVALID_PROJECT"
        );
        input.event = "other".into();
        assert_eq!(
            validate_message("p", &input).err().unwrap().1,
            "INVALID_EVENT"
        );
        let mut headers = HeaderMap::new();
        assert_eq!(
            authorize_token("secret", &headers).err().unwrap().0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
        assert_eq!(
            authorize_token("secret", &headers).err().unwrap().0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(AUTHORIZATION, "Bearer secret".parse().unwrap());
        assert!(authorize_token("secret", &headers).is_ok());
        let encoded = serde_json::to_vec(&serde_json::json!({"title": "Тест 測試"})).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&encoded).unwrap()["title"],
            "Тест 測試"
        );
    }
}
