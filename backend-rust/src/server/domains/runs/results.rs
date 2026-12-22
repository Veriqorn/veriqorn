//! The results page of a run: tests with labels, steps, files, diagnostics and
//! history.

use super::{
    not_found, run_id,
    trace::{TraceLinks, public_base_url},
};
use crate::{
    run_results::{self, AttachmentTables},
    server::{
        auth::{CurrentUser, ProjectViewer},
        error::HttpError,
        http::{Reply, ok},
        state::ServerState,
        timestamps,
        validation::to_iso,
    },
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
};
use chrono::Utc;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    mem,
};

type Row = Map<String, Value>;

/// Deeper steps become a flat list, so no report can exhaust the stack of the
/// server or of a client.
const MAX_STEP_DEPTH: usize = 50;

/// Names that reports use for the label with the id of a test case, as
/// [`normalized`] writes them.
const ID_LABELS: &[&str] = &[
    "allure_id",
    "allureid",
    "as_id",
    "testcaseid",
    "test_case_id",
    "test_case",
];

pub async fn list(
    State(state): State<ServerState>,
    access: ProjectViewer,
    Path((_, run)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Reply, HttpError> {
    page(&state, &access.project_id, &access.user, &run, &headers).await
}

/// The page for a user who may view the project.
pub async fn page(
    state: &ServerState,
    project: &str,
    user: &CurrentUser,
    run: &str,
    headers: &HeaderMap,
) -> Result<Reply, HttpError> {
    let run = run_id(run)?;
    let db = state.db().await?;
    let snapshot = run_results::fetch_snapshot(&**db, AttachmentTables::ALL, project, run)
        .await?
        .ok_or_else(|| not_found(run))?;
    drop(db);
    let links = TraceLinks {
        config: &state.config,
        base_url: public_base_url(&state.config, headers),
        run_id: run,
        project_id: project,
        user_id: user.id,
        now: Utc::now(),
    };
    Ok(ok(assemble(run, parse(&snapshot)?, &links)))
}

#[derive(Deserialize)]
struct Snapshot {
    results: Vec<Row>,
    steps: Vec<Row>,
    attachments: Vec<Row>,
    /// Newest first, at most ten of each name.
    history: Vec<Row>,
}

/// The name of a test result, and the message and the stack trace that the page
/// shows for it. `None` when the result is gone.
pub async fn failure(
    state: &ServerState,
    project: &str,
    run: i32,
    result: &str,
) -> Result<Option<[String; 3]>, HttpError> {
    let row = state
        .db()
        .await?
        .query_opt(
            r#"SELECT result.name, coalesce((
                   SELECT json_agg(step ORDER BY step."startTime", step.id) FROM (
                       SELECT id, name, status, "startTime", "parentStepId", "testResultId",
                           CASE WHEN lower(status) IN ('failed', 'broken')
                               THEN "statusDetails" END AS "statusDetails"
                       FROM public.test_step WHERE "testResultId" = result.id
                   ) AS step
               )::text, '[]')
               FROM public.test_result AS result
               WHERE result.id = $1::text::uuid AND result."testRunId" = $2"#,
            &[&result, &run],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };
    let links = TraceLinks {
        config: &state.config,
        base_url: String::new(),
        run_id: run,
        project_id: project,
        user_id: 0,
        now: Utc::now(),
    };
    let built = StepTree::new(parse(row.get(1))?, Vec::new(), &links).of_result(result);
    let shown = diagnostics("", &built);
    let text = |name: &str| shown[name].as_str().unwrap_or_default().to_owned();
    let texts = [row.get(0), text("message"), text("stackTrace")];
    Ok(Some(texts))
}

/// Reports with cut texts can have one half of a character pair (`\ud83d`),
/// which PostgreSQL and JavaScript accept in JSON.
fn parse<T: DeserializeOwned>(snapshot: &str) -> Result<T, HttpError> {
    serde_json::from_str(snapshot)
        .or_else(|_| serde_json::from_str(&without_half_characters(snapshot)))
        .map_err(HttpError::internal)
}

/// Writes `\ufffd` in place of every escaped surrogate that has no partner.
pub fn without_half_characters(json: &str) -> String {
    let unit = |at: usize| {
        let digits = json.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(digits, 16).ok()
    };
    let mut repaired = String::with_capacity(json.len());
    let (mut copied, mut at) = (0, 0);
    while let Some(found) = json[at..].find('\\') {
        at += found;
        at += match unit(at) {
            Some(0xd800..=0xdbff) if matches!(unit(at + 6), Some(0xdc00..=0xdfff)) => 12,
            Some(0xd800..=0xdfff) => {
                repaired.push_str(&json[copied..at]);
                repaired.push_str("\\ufffd");
                copied = at + 6;
                6
            }
            Some(_) => 6,
            // An escape of one character. It is ASCII, as the text is JSON.
            None => 2,
        };
    }
    repaired.push_str(&json[copied..]);
    repaired
}

fn assemble(run: i32, snapshot: Snapshot, links: &TraceLinks<'_>) -> Value {
    let mut history: HashMap<String, Vec<Value>> = HashMap::new();
    for mut item in snapshot.history {
        let Some(Value::String(name)) = item.remove("name") else {
            continue;
        };
        publish_times(&mut item);
        history.entry(name).or_default().push(item.into());
    }
    let mut steps = StepTree::new(snapshot.steps, snapshot.attachments, links);

    let mut total_attachments = 0;
    let mut counts = HashMap::from(["passed", "failed", "broken", "skipped"].map(|s| (s, 0)));
    let items: Vec<Value> = snapshot
        .results
        .into_iter()
        .map(|mut result| {
            let id = text(&result, "id").to_owned();
            let status = text(&result, "status").to_owned();
            if let Some(count) = counts.get_mut(status.as_str()) {
                *count += 1;
            }
            let built = steps.of_result(&id);
            total_attachments += built.files;

            let uuid = text(&result, "uuid");
            let history_id = if uuid.is_empty() { &id } else { uuid }.to_owned();
            let history = history.get(text(&result, "name")).cloned();
            let history = history.unwrap_or_default();
            let retries: Vec<&Value> = history
                .iter()
                .filter(|item| item["id"] != id.as_str() && item["uuid"] == history_id.as_str())
                .collect();
            let labels = labels(result.get("labels"), result.get("parameters"));

            let fields = [
                ("allureId", json!(test_case_id(&labels))),
                ("retries", json!(retries)),
                ("historyId", json!(history_id)),
                ("history", history.into()),
                (
                    "labels",
                    labels
                        .into_iter()
                        .map(|(name, value)| json!({"name": name, "value": value}))
                        .collect(),
                ),
                ("diagnostics", diagnostics(&status, &built)),
                ("totalAttachments", json!(built.files)),
                ("attachments", built.attachments.into()),
                ("steps", built.steps.into()),
            ];
            publish_times(&mut result);
            result.extend(fields.map(|(name, value)| (name.to_owned(), value)));
            result.into()
        })
        .collect();
    json!({
        "total": items.len(),
        "meta": {
            "runId": run.to_string(),
            "generatedAt": timestamps::now(),
            "totalResults": items.len(),
            "passedCount": counts["passed"],
            "failedCount": counts["failed"],
            "brokenCount": counts["broken"],
            "skippedCount": counts["skipped"],
            "totalAttachments": total_attachments,
        },
        "items": items,
    })
}

fn text<'a>(row: &'a Row, name: &str) -> &'a str {
    row.get(name).and_then(Value::as_str).unwrap_or_default()
}

/// Rewrites `startTime` and `endTime` for the API, and fills in a `duration`
/// that is empty. The rest of the row can have a schema of its own.
fn publish_times(row: &mut Row) {
    let [start, end] = ["startTime", "endTime"].map(|name| {
        let time = timestamps::parse(row.get(name)?.as_str()?)?;
        row.insert(name.to_owned(), to_iso(time).into());
        Some(time.timestamp_millis())
    });
    if let (Some(start), Some(end), Some(Value::Null)) = (start, end, row.get("duration")) {
        row.insert("duration".to_owned(), json!((end - start).max(0)));
    }
}

/// What belongs to one result.
#[derive(Default)]
struct Built {
    steps: Vec<Value>,
    /// The files of the result itself.
    attachments: Vec<Value>,
    /// All files, those of the steps too.
    files: usize,
    /// The name and the details of the first step that failed.
    failure: Option<(Value, Value)>,
}

/// The steps and files of a run. Each step is handed out once.
struct StepTree {
    steps: Vec<Row>,
    /// Steps without a parent, by result.
    roots: HashMap<String, Vec<usize>>,
    children: HashMap<String, Vec<usize>>,
    /// By step, or by result for the files that have no step.
    files: HashMap<String, Vec<Value>>,
}

impl StepTree {
    /// The steps come in the order of their start.
    fn new(steps: Vec<Row>, attachments: Vec<Row>, links: &TraceLinks<'_>) -> Self {
        let mut files: HashMap<String, Vec<Value>> = HashMap::new();
        for mut attachment in attachments {
            let owners = ["stepId", "testResultId"].map(|name| attachment.remove(name));
            let owner = owners.into_iter().flatten().find(|owner| !owner.is_null());
            let Some(Value::String(owner)) = owner else {
                continue;
            };
            let mut attachment = attachment.into();
            links.add_to(&mut attachment);
            files.entry(owner).or_default().push(attachment);
        }
        let ids: HashSet<&str> = steps.iter().map(|step| text(step, "id")).collect();
        let mut roots: HashMap<String, Vec<usize>> = HashMap::new();
        let mut children: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, step) in steps.iter().enumerate() {
            let parent = text(step, "parentStepId");
            let (group, owner) = if ids.contains(parent) {
                (&mut children, parent)
            } else {
                (&mut roots, text(step, "testResultId"))
            };
            group.entry(owner.to_owned()).or_default().push(index);
        }
        Self {
            steps,
            roots,
            children,
            files,
        }
    }

    fn of_result(&mut self, id: &str) -> Built {
        let attachments = self.files.remove(id).unwrap_or_default();
        let mut built = Built {
            files: attachments.len(),
            attachments,
            ..Built::default()
        };
        for index in self.roots.remove(id).unwrap_or_default() {
            let step = self.step(index, 1, &mut built);
            built.steps.push(step);
        }
        built
    }

    /// Goes through the steps in the order in which a report shows them.
    fn step(&mut self, index: usize, depth: usize, built: &mut Built) -> Value {
        let (mut step, children) = self.take(index, built);
        let mut nested = Vec::with_capacity(children.len());
        if depth < MAX_STEP_DEPTH {
            for child in children {
                nested.push(self.step(child, depth + 1, built));
            }
        } else {
            let mut waiting: Vec<usize> = children.into_iter().rev().collect();
            while let Some(child) = waiting.pop() {
                let (child, children) = self.take(child, built);
                waiting.extend(children.into_iter().rev());
                nested.push(child);
            }
        }
        step["childSteps"] = nested.into();
        step
    }

    /// The step without its children, and the children.
    fn take(&mut self, index: usize, built: &mut Built) -> (Value, Vec<usize>) {
        let mut step = mem::take(&mut self.steps[index]);
        publish_times(&mut step);
        let id = text(&step, "id").to_owned();
        let files = self.files.remove(&id).unwrap_or_default();
        built.files += files.len();
        let mut step: Value = step.into();
        step["attachments"] = files.into();
        step["childSteps"] = json!([]);
        if built.failure.is_none() && is_failure(step["status"].as_str().unwrap_or_default()) {
            built.failure = Some((step["name"].clone(), step["statusDetails"].clone()));
        }
        (step, self.children.remove(&id).unwrap_or_default())
    }
}

fn is_failure(status: &str) -> bool {
    status.eq_ignore_ascii_case("failed") || status.eq_ignore_ascii_case("broken")
}

fn diagnostics(status: &str, built: &Built) -> Value {
    let (step, details) = built.failure.clone().unwrap_or_default();
    let first = |names: &[&str]| {
        let mut texts = names.iter().map(|name| &details[*name]);
        texts.find(|text| text.is_string()).cloned()
    };
    let message = if details.is_string() {
        Some(details.clone())
    } else {
        first(&["message"])
    };
    let unknown = || is_failure(status).then(|| json!("Failure diagnostics unavailable"));
    json!({
        "status": if status.is_empty() { "unknown".to_owned() } else { status.to_lowercase() },
        "failedStepName": step,
        "message": message.filter(|message| message != "").or_else(unknown),
        "stackTrace": first(&["trace", "stackTrace", "stacktrace"]),
        "hasAttachments": built.files > 0,
    })
}

/// The labels of a result as pairs of name and value. A result without labels
/// shows its parameters instead.
pub fn labels(labels: Option<&Value>, parameters: Option<&Value>) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut places = HashMap::new();
    let entries = labels.and_then(Value::as_array).into_iter().flatten();
    for (index, entry) in entries.enumerate() {
        let (name, value) = pair(entry, || format!("label_{}", index + 1));
        let name = name.trim();
        if entry.is_object() && (name.is_empty() || value.is_empty()) {
            continue;
        }
        let label = (name.to_owned(), value.clone());
        // Of two spellings of a label the last one stays, in the first place.
        match places.get(&(normalized(name), value.clone())) {
            Some(place) => found[*place] = label,
            None => {
                places.insert((normalized(name), value), found.len());
                found.push(label);
            }
        }
    }
    if !found.is_empty() {
        return found;
    }
    match parameters {
        Some(Value::Array(entries)) => entries
            .iter()
            .enumerate()
            .map(|(index, entry)| pair(entry, || format!("param_{}", index + 1)))
            .filter(|(name, _)| !name.is_empty())
            .collect(),
        Some(Value::Object(fields)) => fields
            .iter()
            .map(|(name, value)| (name.clone(), plain(value).into_owned()))
            .collect(),
        _ => Vec::new(),
    }
}

/// Reads `{"name": …, "value": …}`, `{"<name>": …}`, or a bare value.
fn pair(entry: &Value, unnamed: impl FnOnce() -> String) -> (String, String) {
    let Some(fields) = entry.as_object() else {
        return (unnamed(), plain(entry).into_owned());
    };
    let value = |value: Option<&Value>| value.map(|v| plain(v).into_owned()).unwrap_or_default();
    if fields.contains_key("name") || fields.contains_key("value") {
        let name = fields.get("name").filter(|name| is_truthy(name));
        let name = name.map_or_else(unnamed, |name| plain(name).into_owned());
        return (name, value(fields.get("value")));
    }
    match fields.iter().next() {
        Some((name, field)) => (name.clone(), value(Some(field))),
        None => (unnamed(), String::new()),
    }
}

pub fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

pub fn plain(value: &Value) -> Cow<'_, str> {
    match value {
        Value::Null => "".into(),
        Value::String(text) => text.into(),
        // `1.0` is `1`, as in JavaScript.
        Value::Number(number) if number.is_f64() => {
            number.as_f64().unwrap_or_default().to_string().into()
        }
        value => value.to_string().into(),
    }
}

fn normalized(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut separated = false;
    for c in name.to_lowercase().chars() {
        let separator = c.is_whitespace() || c == '.' || c == '-';
        if !separator {
            normalized.push(c);
        } else if !separated {
            normalized.push('_');
        }
        separated = separator;
    }
    normalized
}

pub fn test_case_id(labels: &[(String, String)]) -> Option<&str> {
    let mut labels = labels.iter();
    let (_, id) = labels.find(|(name, _)| ID_LABELS.contains(&normalized(name).as_str()))?;
    Some(id.trim()).filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::config::Config;

    fn assembled(snapshot: Value) -> Value {
        let config = Config::from_lookup(|name| match name {
            "DATABASE_URL" => Some("postgresql://nobody@127.0.0.1:1/none".into()),
            "JWT_SECRET" => Some("synthetic".into()),
            "NODE_ENV" => Some("test".into()),
            _ => None,
        })
        .unwrap();
        let links = TraceLinks {
            config: &config,
            base_url: "https://qa.example.test".into(),
            run_id: 1,
            project_id: "p",
            user_id: 1,
            now: Utc::now(),
        };
        assemble(1, parse(&snapshot.to_string()).unwrap(), &links)
    }

    fn step(id: &str, parent: Value, status: &str) -> Value {
        json!({"id": id, "name": format!("step {id}"), "status": status, "testResultId": "r",
            "parentStepId": parent, "startTime": "2026-01-02T03:04:05", "endTime": null})
    }

    fn found(labels_: Value, parameters: Value) -> Vec<(String, String)> {
        labels(Some(&labels_), Some(&parameters))
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        let owned = |(name, value): &(&str, &str)| ((*name).to_owned(), (*value).to_owned());
        expected.iter().map(owned).collect()
    }

    #[test]
    fn labels_come_in_many_shapes() {
        assert_eq!(
            found(
                json!([
                    {"name": "suite", "value": "Cart"},
                    {"name": " AS-ID ", "value": 12},
                    {"name": "as_id", "value": "12"},
                    {"severity": "critical"},
                    {"name": "", "value": 1.0},
                    {"name": "empty", "value": ""},
                    {}, "bare", null,
                ]),
                json!([{"name": "unused", "value": 1}])
            ),
            pairs(&[
                ("suite", "Cart"),
                ("as_id", "12"),
                ("severity", "critical"),
                ("label_5", "1"),
                ("label_8", "bare"),
                ("label_9", ""),
            ])
        );
        assert_eq!(
            found(
                json!([]),
                json!([{"name": "browser", "value": "x"}, {"os": {"a": 1}}, 7, {}])
            ),
            pairs(&[
                ("browser", "x"),
                ("os", "{\"a\":1}"),
                ("param_3", "7"),
                ("param_4", "")
            ])
        );
        assert_eq!(
            found(Value::Null, json!({"b": true, "a": null})),
            pairs(&[("a", ""), ("b", "true")])
        );
        assert_eq!(found(Value::Null, json!("text")), pairs(&[]));
        assert_eq!(labels(None, None), pairs(&[]));
    }

    #[test]
    fn the_test_case_id_has_many_names() {
        for name in [
            "ALLURE_ID",
            "allure.id",
            "allureId",
            "AS_ID",
            "testCaseId",
            "Test Case - ID",
        ] {
            let labels = pairs(&[("suite", "1"), (name, " 42 ")]);
            assert_eq!(test_case_id(&labels), Some("42"), "{name}");
        }
        assert_eq!(test_case_id(&pairs(&[("id", "42"), ("as_id", " ")])), None);
    }

    #[test]
    fn steps_files_and_history_come_together() {
        let mut failed = step("b", json!("a"), "failed");
        failed["statusDetails"] = json!({"message": "Expected 1", "trace": "at x"});
        let page = assembled(json!({
            "results": [{
                "id": "r", "uuid": "u", "name": "Cart", "status": "failed",
                "startTime": "2026-01-02T03:04:05.100", "endTime": "2026-01-02T03:04:07",
                "duration": null, "labels": [{"name": "AS_ID", "value": "7"}],
                "parameters": {"startTime": "2026-01-02T03:04:05"},
            }],
            "steps": [step("a", Value::Null, "passed"), failed, step("c", json!("lost"), "passed")],
            "attachments": [
                {"id": "1", "name": "trace", "type": "application/zip", "source": "t.zip",
                 "stepId": "b", "testResultId": "r"},
                {"id": "2", "name": "log", "type": "text/plain", "source": "l.txt",
                 "stepId": null, "testResultId": "r"},
            ],
            "history": [
                {"id": "r", "uuid": "u", "name": "Cart", "status": "failed", "duration": 5,
                 "startTime": "2026-01-02T03:04:05", "endTime": "2026-01-02T03:04:07"},
                {"id": "old", "uuid": "u", "name": "Cart", "status": "passed", "duration": null,
                 "startTime": "2026-01-01T03:04:05", "endTime": "2026-01-01T03:04:06"},
                {"id": "x", "uuid": "other", "name": "Cart", "status": "passed", "duration": null,
                 "startTime": null, "endTime": null},
            ],
        }));
        let result = &page["items"][0];
        assert_eq!(result["startTime"], "2026-01-02T03:04:05.100Z");
        assert_eq!(result["duration"], 1900);
        assert_eq!(result["allureId"], "7");
        assert_eq!(result["historyId"], "u");
        // Data of the user stays as it is.
        assert_eq!(result["parameters"]["startTime"], "2026-01-02T03:04:05");
        assert_eq!(result["steps"].as_array().unwrap().len(), 2);
        let nested = &result["steps"][0]["childSteps"][0];
        assert_eq!(nested["id"], "b");
        assert_eq!(nested["startTime"], "2026-01-02T03:04:05.000Z");
        let trace = &nested["attachments"][0];
        assert_eq!(trace["isTrace"], true);
        assert_eq!(trace["viewerSameOrigin"], true);
        let asset = trace["traceAssetUrl"].as_str().unwrap();
        assert!(asset.starts_with("https://qa.example.test/api/v1/public/traces/"));
        assert_eq!(
            result["attachments"],
            json!([{"id": "2", "name": "log", "type": "text/plain", "source": "l.txt"}])
        );
        assert_eq!(result["totalAttachments"], 2);
        assert_eq!(
            result["diagnostics"],
            json!({"status": "failed", "failedStepName": "step b", "message": "Expected 1",
                "stackTrace": "at x", "hasAttachments": true})
        );
        assert_eq!(result["history"].as_array().unwrap().len(), 3);
        assert_eq!(result["history"][1]["duration"], 1000);
        assert_eq!(result["retries"], json!([result["history"][1]]));
        assert_eq!(page["total"], 1);
        assert_eq!(page["meta"]["failedCount"], 1);
        assert_eq!(page["meta"]["passedCount"], 0);
        assert_eq!(page["meta"]["totalAttachments"], 2);
        assert_eq!(page["meta"]["runId"], "1");
    }

    #[test]
    fn a_trace_of_a_result_may_be_framed() {
        let page = assembled(json!({
            "results": [{"id": "r", "uuid": "u", "name": "Cart", "status": "failed"}],
            "steps": [],
            "attachments": [
                {"id": "1", "name": "trace", "type": "application/zip", "source": "t.zip",
                 "stepId": null, "testResultId": "r"},
                {"id": "2", "name": "log", "type": "text/plain", "source": "l.txt",
                 "stepId": null, "testResultId": "r"},
            ],
            "history": [],
        }));
        let files = &page["items"][0]["attachments"];
        assert_eq!(files[0]["viewerSameOrigin"], true);
        assert!(files[1].get("viewerSameOrigin").is_none());
    }

    #[test]
    fn very_deep_steps_become_a_list() {
        let count = 3000;
        let steps: Vec<Value> = (0..count)
            .map(|n| {
                let parent = if n == 0 {
                    Value::Null
                } else {
                    json!((n - 1).to_string())
                };
                step(&n.to_string(), parent, "passed")
            })
            .collect();
        let page = assembled(json!({
            "results": [{"id": "r", "name": "Deep", "status": "passed"}],
            "steps": steps, "attachments": [], "history": [],
        }));
        let mut level = &page["items"][0]["steps"];
        for _ in 1..MAX_STEP_DEPTH {
            level = &level[0]["childSteps"];
        }
        let list = level[0]["childSteps"].as_array().unwrap();
        assert_eq!(list.len(), count - MAX_STEP_DEPTH);
        assert_eq!(list[1]["id"], (MAX_STEP_DEPTH + 1).to_string());
        assert_eq!(list[1]["childSteps"], json!([]));
    }

    #[test]
    fn half_of_a_character_pair_does_not_hide_the_page() {
        let read =
            |json: &str| serde_json::from_str::<Value>(&without_half_characters(json)).unwrap();
        assert_eq!(
            read(r#"["a\ud83d","\ude00b"]"#),
            json!(["a\u{fffd}", "\u{fffd}b"])
        );
        assert_eq!(
            read(r#"["\ud83d\ude00","\ud83d\ud83d\ude00"]"#),
            json!(["😀", "\u{fffd}😀"])
        );
        assert_eq!(
            read(r#"["\\ud83d","\"я\u0416\n"]"#),
            json!(["\\ud83d", "\"яЖ\n"])
        );
    }
}
