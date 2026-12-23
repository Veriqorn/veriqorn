use serde_json::Value;
use tokio_postgres::{Error, GenericClient};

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
            choose_event(&events(&["run-broken", "run-completion"]), 1.0, 2.0),
            Some("run-broken")
        );
        assert_eq!(
            choose_event(&events(&["run-completion"]), -1.0, 0.0),
            Some("run-completion")
        );
    }
}

pub struct MessageInput {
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

#[cfg(test)]
mod message_tests {
    use super::*;
    #[test]
    fn full_messages_cover_events_and_optional_values() {
        let mut input = MessageInput {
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
        input.branch = None;
        assert_eq!(
            message_text(&input).unwrap().1,
            "Status: failed\nPassed: undefined/3\nFailed: -1\nBroken: 0\nSkipped: null"
        );
        input.event = "other".into();
        assert_eq!(message_text(&input), None);
    }
}
