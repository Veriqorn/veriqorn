//! Sends the notifications about a completed run.

use super::{Destination, destinations, load_rules, nonempty, record_delivery, send};
use crate::{
    notifications::{MessageInput, choose_event, message_text},
    server::{error::HttpError, state::ServerState, timestamps::now},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::time::Duration;

const EVENTS: [&str; 3] = ["run-broken", "run-completion", "run-failed"];

/// Works in the background, because a delivery for each test can take minutes.
/// `run` is the run as the API shows it. A delivery that the server could not
/// finish before it stopped is not repeated.
pub fn dispatch(state: &ServerState, project: &str, run: Value) {
    let (state, project) = (state.clone(), project.to_owned());
    tokio::spawn(async move {
        if let Err(error) = notify(&state, &project, &run).await {
            eprintln!("Notifications about run {} stopped: {error}", run["id"]);
        }
    });
}

async fn notify(state: &ServerState, project: &str, run: &Value) -> Result<(), HttpError> {
    let rules = load_rules(state, project).await?;
    let Some(plan) = Plan::new(&rules, &run["stats"]) else {
        return Ok(());
    };
    let destinations: Vec<Destination<'_>> = destinations(&rules).collect();
    if destinations.is_empty() {
        return Ok(());
    }
    let tests = if plan.per_test {
        tests(state, run).await?
    } else {
        Vec::new()
    };
    let delivery = Delivery {
        state,
        project,
        run,
        event: plan.event,
    };
    for destination in &destinations {
        if tests.is_empty() {
            let summary = delivery.summary();
            delivery.deliver(destination, summary, "summary").await?;
        }
        for (index, test) in tests.iter().enumerate() {
            if index > 0 {
                tokio::time::sleep(plan.delay).await;
            }
            let payload = delivery.test(test, index + 1, tests.len());
            let suffix = format!("test-{}", test["id"].as_str().unwrap_or_default());
            delivery.deliver(destination, payload, &suffix).await?;
        }
        if plan.per_test && plan.completion_notice {
            if !tests.is_empty() {
                tokio::time::sleep(plan.delay).await;
            }
            let notice = delivery.completion(tests.len());
            delivery.deliver(destination, notice, "completion").await?;
        }
    }
    Ok(())
}

/// What the rules say about this run.
#[derive(Debug, PartialEq)]
struct Plan {
    event: &'static str,
    per_test: bool,
    delay: Duration,
    completion_notice: bool,
}

impl Plan {
    /// `None` when there is nothing to send. Rules can have their fields one
    /// level deeper, in `rules`.
    fn new(rules: &Value, stats: &Value) -> Option<Self> {
        if !rules.is_object() {
            return None;
        }
        let flag = |name: &str| {
            let flag = rules[name].as_bool();
            flag.or_else(|| rules["rules"][name].as_bool())
        };
        let count = |name: &str| stats[name].as_f64().unwrap_or_default();
        let (failed, broken) = (count("failed"), count("broken"));
        if flag("enabled") == Some(false)
            || flag("sendWhenFailedOnly") == Some(true) && failed + broken == 0.0
        {
            return None;
        }
        let wanted = rules["events"].as_array();
        let wanted = wanted.or_else(|| rules["rules"]["events"].as_array());
        let mut events: Vec<String> = wanted
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|event| EVENTS.contains(event))
            .map(str::to_owned)
            .collect();
        if events.is_empty() {
            events.push("run-completion".into());
        }
        let mode = rules["deliveryMode"].as_str();
        let mode = mode.or_else(|| rules["rules"]["deliveryMode"].as_str());
        let delay = rules["deliveryDelaySeconds"].as_f64();
        let delay = delay.or_else(|| rules["rules"]["deliveryDelaySeconds"].as_f64());
        Some(Self {
            event: choose_event(&events, failed, broken)?,
            per_test: mode == Some("per-test"),
            // The cast turns a negative number into zero.
            delay: Duration::from_secs(delay.unwrap_or_default() as u64),
            completion_notice: flag("sendCompletionNotice").unwrap_or(true),
        })
    }
}

async fn tests(state: &ServerState, run: &Value) -> Result<Vec<Value>, HttpError> {
    let run_id = run["id"].as_i64().and_then(|id| i32::try_from(id).ok());
    let rows = state
        .db()
        .await?
        .query(
            r#"
        SELECT json_build_object('id', id, 'name', name, 'status', status, 'duration',
            COALESCE(duration, GREATEST(0, floor(extract(epoch FROM "endTime" - "startTime") * 1000))))
        FROM public.test_result WHERE "testRunId" = $1
        ORDER BY "startTime", name, id
    "#,
            &[&run_id],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

struct Delivery<'a> {
    state: &'a ServerState,
    project: &'a str,
    run: &'a Value,
    event: &'static str,
}

impl Delivery<'_> {
    /// Sends a payload once. An error means that the project is gone, archived,
    /// or cannot be read, so the rest must not be sent.
    async fn deliver(
        &self,
        destination: &Destination<'_>,
        payload: Value,
        suffix: &str,
    ) -> Result<(), HttpError> {
        let (project, event, run_id) = (self.project, self.event, &self.run["id"]);
        let key = format!(
            "notification:{project}:{event}:{run_id}:{}:{suffix}",
            destination.id
        );
        if self.is_sent(&key).await? {
            return Ok(());
        }
        let mut record = json!({
            "event": event,
            "destinationId": destination.id,
            "destinationType": destination.kind,
            "attempt": 1,
            "triggeredBy": "run-completion",
            "dedupeKey": key,
            "runId": run_id,
            "timeZone": "UTC",
        });
        if let Some(url) = destination.url {
            let payload = if destination.kind == "slack" {
                slack(&payload)
            } else {
                payload
            };
            let (status, error, code) = send(self.state, url, &payload).await;
            record["status"] = json!(status);
            record["errorMessage"] = json!(error);
            record["responseCode"] = json!(code);
            record["requestPayload"] = json!(payload.to_string());
            record["deliveredAt"] = json!((status == "sent").then(now));
        } else {
            record["status"] = json!("skipped");
            record["errorMessage"] = json!("Destination has no URL configured");
        }
        // The message is out. A history that cannot be written must not stop the
        // others.
        if let Err(error) = record_delivery(self.state, project, &record).await {
            eprintln!("Unable to record a notification about run {run_id}: {error}");
        }
        Ok(())
    }

    async fn is_sent(&self, key: &str) -> Result<bool, HttpError> {
        let row = self
            .state
            .db()
            .await?
            .query_opt(
                r#"
            SELECT EXISTS (
                SELECT 1 FROM public.notification_delivery WHERE "dedupeKey" = $2 AND status = 'sent'
            ) FROM public.project WHERE id = $1 AND NOT "isArchived"
        "#,
                &[&self.project, &key],
            )
            .await?;
        let row = row.ok_or_else(|| {
            HttpError::not_found("PROJECT_NOT_FOUND", "The project is archived or deleted")
        })?;
        Ok(row.get(0))
    }

    fn payload(&self, title: String, message: String) -> Value {
        let run = self.run;
        json!({
            "event": self.event,
            "title": title,
            "message": message,
            "projectId": self.project,
            "run": {
                "id": run["id"],
                "name": run["name"],
                "status": run["status"],
                "branch": run["branch"],
                "environment": run["environment"],
                "startTime": run["startTime"],
                "endTime": run["endTime"],
                "stats": run["stats"],
            },
            "sentAt": now(),
        })
    }

    fn text(&self, name: &str) -> &str {
        self.run[name].as_str().unwrap_or_default()
    }

    fn summary(&self) -> Value {
        let stats = &self.run["stats"];
        let (title, message) = message_text(&MessageInput {
            project_id: self.project.into(),
            event: self.event.into(),
            name: self.text("name").into(),
            status: self.text("status").into(),
            passed: stats["passed"].to_string(),
            total: stats["total"].to_string(),
            failed: stats["failed"].to_string(),
            broken: stats["broken"].to_string(),
            skipped: stats["skipped"].to_string(),
            branch: nonempty(&self.run["branch"]).map(str::to_owned),
            environment: nonempty(&self.run["environment"]).map(str::to_owned),
        })
        .expect("a known event");
        let mut payload = self.payload(title, message);
        payload["chart"] = chart(stats);
        payload
    }

    fn test(&self, test: &Value, position: usize, total: usize) -> Value {
        let text = |name: &str| test[name].as_str().unwrap_or_default();
        let mut lines = vec![
            format!("Run: {}", self.text("name")),
            format!("Test: {}", text("name")),
            format!("Status: {}", text("status")),
            format!("Run status: {}", self.text("status")),
        ];
        for (label, name) in [("Branch", "branch"), ("Environment", "environment")] {
            if let Some(value) = nonempty(&self.run[name]) {
                lines.push(format!("{label}: {value}"));
            }
        }
        let title = format!("Test {position}/{total}: {}", text("name"));
        let mut payload = self.payload(title, lines.join("\n"));
        payload["kind"] = json!("test");
        payload["test"] = test.clone();
        payload
    }

    fn completion(&self, tests: usize) -> Value {
        let title = format!("Notification delivery complete: {}", self.text("name"));
        let message = match tests {
            0 => "No test notifications were sent.".to_owned(),
            1 => "Sent 1 test notification for this run.".to_owned(),
            _ => format!("Sent {tests} test notifications for this run."),
        };
        let mut payload = self.payload(title, message);
        payload["kind"] = json!("completion");
        payload
    }
}

fn slack(payload: &Value) -> Value {
    let text = |name: &str| payload[name].as_str().unwrap_or_default();
    let mut body = json!({"text": format!("{}\n{}", text("title"), text("message"))});
    let chart = &payload["chart"];
    if chart.is_object() {
        body["image"] = json!({"dataUrl": chart["dataUrl"], "mimeType": chart["mimeType"]});
        body["chart"] = chart.clone();
    }
    body
}

/// A donut with the shares of the statuses.
fn chart(stats: &Value) -> Value {
    const RADIUS: f64 = 84.0;
    let count = |name: &str| stats[name].as_i64().unwrap_or_default().max(0);
    let [passed, failed, broken, skipped] = ["passed", "failed", "broken", "skipped"].map(count);
    let sum = (passed + failed + broken + skipped).max(1) as f64;
    let circumference = 2.0 * std::f64::consts::PI * RADIUS;
    let mut offset = 0.0;
    let mut arcs = String::new();
    for (value, color) in [
        (passed, "#16a34a"),
        (failed, "#dc2626"),
        (broken, "#f59e0b"),
        (skipped, "#6b7280"),
    ] {
        if value == 0 {
            continue;
        }
        let length = value as f64 / sum * circumference;
        let rest = circumference - length;
        arcs.push_str(&format!(
            "<circle cx=\"120\" cy=\"120\" r=\"{RADIUS}\" fill=\"none\" stroke=\"{color}\" \
             stroke-linecap=\"round\" stroke-width=\"26\" stroke-dasharray=\"{length} {rest}\" \
             stroke-dashoffset=\"-{offset}\" transform=\"rotate(-90 120 120)\"/>"
        ));
        offset += length;
    }
    let total = count("total");
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="240" height="240" viewBox="0 0 240 240" role="img" aria-label="Test run donut chart"><rect width="100%" height="100%" rx="24" fill="#ffffff"/><circle cx="120" cy="120" r="{RADIUS}" fill="none" stroke="#e5e7eb" stroke-width="26"/>{arcs}<circle cx="120" cy="120" r="42" fill="#ffffff"/><text x="120" y="116" text-anchor="middle" font-size="26" font-weight="700" fill="#111827">{total}</text><text x="120" y="138" text-anchor="middle" font-size="12" fill="#6b7280">tests</text><text x="24" y="214" font-size="11" fill="#374151">Passed {passed} · Failed {failed} · Broken {broken} · Skipped {skipped}</text></svg>"##
    );
    let encoded = STANDARD.encode(&svg);
    json!({
        "kind": "donut",
        "mimeType": "image/svg+xml",
        "dataUrl": format!("data:image/svg+xml;base64,{encoded}"),
        "svg": svg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_decide_what_is_sent() {
        let plan = |rules: Value, failed: i64, broken: i64| {
            Plan::new(&rules, &json!({"failed": failed, "broken": broken}))
        };
        let event = |rules, failed, broken| plan(rules, failed, broken).map(|plan| plan.event);
        assert_eq!(
            plan(json!({}), 0, 0),
            Some(Plan {
                event: "run-completion",
                per_test: false,
                delay: Duration::ZERO,
                completion_notice: true,
            })
        );
        assert_eq!(event(json!({"enabled": false}), 0, 0), None);
        assert_eq!(event(json!("text"), 0, 0), None);
        let failures = json!({"events": ["run-failed", "run-broken", "other"]});
        assert_eq!(event(failures.clone(), 0, 0), None);
        assert_eq!(event(failures.clone(), 2, 0), Some("run-failed"));
        assert_eq!(event(failures, 2, 1), Some("run-broken"));
        let failed_only = json!({"sendWhenFailedOnly": true});
        assert_eq!(event(failed_only.clone(), 0, 0), None);
        assert_eq!(event(failed_only, 1, 0), Some("run-completion"));
        let nested = json!({"rules": {
            "events": ["run-failed"], "deliveryMode": "per-test",
            "deliveryDelaySeconds": 2.9, "sendCompletionNotice": false,
        }});
        assert_eq!(
            plan(nested, 1, 0),
            Some(Plan {
                event: "run-failed",
                per_test: true,
                delay: Duration::from_secs(2),
                completion_notice: false,
            })
        );
        let negative = plan(json!({"deliveryDelaySeconds": -5}), 0, 0);
        assert_eq!(negative.unwrap().delay, Duration::ZERO);
    }

    #[test]
    fn the_chart_is_readable_text() {
        let chart =
            chart(&json!({"total": 4, "passed": 3, "failed": 1, "broken": 0, "skipped": 0}));
        let svg = chart["svg"].as_str().unwrap();
        assert!(svg.contains("Passed 3 · Failed 1 · Broken 0 · Skipped 0"));
        assert_eq!(svg.matches("rotate(-90").count(), 2);
        let encoded = chart["dataUrl"]
            .as_str()
            .unwrap()
            .split_once(',')
            .unwrap()
            .1;
        assert_eq!(STANDARD.decode(encoded).unwrap(), svg.as_bytes());
    }
}
