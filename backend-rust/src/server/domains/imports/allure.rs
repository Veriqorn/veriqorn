//! Turns a `*-result.json` file of Allure into what the database stores.
//!
//! A report can come from anywhere, so every value may have a wrong type, and
//! none of them may cost the other results of the import.

use super::report::RESULT;
use crate::server::{
    domains::runs::{
        results::{self, is_truthy, plain, without_half_characters},
        trace::is_trace,
    },
    hex,
    storage::Category,
    timestamps::now,
    validation::{parse_date_time, to_iso},
};
use chrono::{DateTime, Datelike, Utc};
use ring::digest;
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, mem};
use uuid::{Uuid, Variant};

/// The largest file with a result.
pub const MAX_RESULT: u64 = 16 * 1024 * 1024;
/// How much memory the parsed file may take, as [`cost`] estimates it.
const MAX_COST: usize = 64 * 1024 * 1024;
const MAX_STEP_DEPTH: usize = 50;
/// How many steps and files a result may have.
const MAX_ROWS: usize = 10_000;

const STATUSES: &[&str] = &["passed", "failed", "broken", "skipped"];
/// The labels that say where a test is. A runner gives the same ones each time.
const PLACES: &[&str] = &[
    "parentSuite",
    "suite",
    "subSuite",
    "package",
    "testClass",
    "testMethod",
];
/// Labels that the import adds. A report cannot set them.
const ID_STATUS: &str = "veriqorn.testCaseId.status";
const ID_OWNER: &str = "veriqorn.testCaseId.owner";
/// The limits of the columns of `test_case_id_registry`.
const MAX_ID: usize = 128;
const MAX_IDENTITY: usize = 400;

pub struct TestResult {
    pub name: String,
    pub uuid: String,
    pub status: &'static str,
    pub start: String,
    pub end: String,
    labels: Vec<(String, String)>,
    pub parameters: Option<Value>,
    /// The number of the test case and what identifies the test.
    pub test_case: Option<(String, String)>,
    /// A parent comes before its children.
    pub steps: Vec<Step>,
    pub files: Vec<FileRef>,
    /// What is not stored as the report has it.
    pub warnings: Vec<&'static str>,
    /// How much memory it takes at most, in bytes.
    pub cost: usize,
}

pub struct Step {
    /// The index of the parent.
    pub parent: Option<usize>,
    pub name: String,
    pub status: String,
    pub stage: String,
    pub start: String,
    pub end: String,
    pub details: Option<Value>,
    pub parameters: Value,
}

/// A file that the report names. It may not have it.
pub struct FileRef {
    /// The index of the step that it belongs to.
    pub step: Option<usize>,
    pub name: String,
    pub content_type: String,
    /// The name of the file in the report.
    pub source: String,
}

impl FileRef {
    pub fn category(&self) -> Category {
        category(&self.name, &self.content_type, &self.source)
    }
}

pub fn category(name: &str, content_type: &str, source: &str) -> Category {
    if is_trace(name, content_type, source) {
        Category::Traces
    } else if content_type.to_lowercase().starts_with("image/") {
        Category::Screenshots
    } else {
        Category::Artifacts
    }
}

impl TestResult {
    pub fn place(&self) -> Place {
        Place::new(&self.labels, self.parameters.as_ref())
    }

    /// The labels, and whether another test has the number of the test case.
    pub fn labels_json(&self, owner: Option<&str>) -> String {
        let label = |name: &str, value: &str| json!({"name": name, "value": value});
        let mut labels: Vec<Value> = self.labels.iter().map(|(n, v)| label(n, v)).collect();
        if let (Some((_, identity)), Some(owner)) = (&self.test_case, owner) {
            if owner == identity {
                labels.push(label(ID_STATUS, "claimed"));
            } else {
                labels.push(label(ID_STATUS, "conflict"));
                labels.push(label(ID_OWNER, owner));
            }
        }
        json!(labels).to_string()
    }
}

/// What tells tests with the same name apart. It has only checksums, because an
/// import remembers the places of all its tests, and the texts can be long.
#[derive(Debug, PartialEq)]
pub struct Place {
    labels: Vec<Option<Checksum>>,
    parameters: Checksum,
}

pub type Checksum = [u8; 32];

pub fn checksum(text: &str) -> Checksum {
    let mut checksum = [0; 32];
    let digest = digest::digest(&digest::SHA256, text.as_bytes());
    checksum.copy_from_slice(digest.as_ref());
    checksum
}

impl Place {
    fn new(labels: &[(String, String)], parameters: Option<&Value>) -> Self {
        let find = |place: &&str| {
            let found = labels.iter().find(|(name, _)| name == place);
            found.map(|(_, value)| checksum(value))
        };
        Self {
            labels: PLACES.iter().map(find).collect(),
            parameters: checksum(&parameters.unwrap_or(&Value::Null).to_string()),
        }
    }

    pub fn parameters(&self) -> &Checksum {
        &self.parameters
    }

    /// Identifies the test with this name and these `parameters` instead of the own
    /// ones.
    pub fn test(&self, name: &Checksum, parameters: &Checksum) -> Checksum {
        let mut all = digest::Context::new(&digest::SHA256);
        all.update(name);
        for label in &self.labels {
            all.update(label.as_ref().map_or(&[], |label| &label[..]));
            all.update(b";");
        }
        all.update(parameters);
        let mut checksum = [0; 32];
        checksum.copy_from_slice(all.finish().as_ref());
        checksum
    }

    /// The place of a stored result.
    pub fn stored(labels: Option<&Value>, parameters: Option<&Value>) -> Self {
        Self::new(&results::labels(labels, None), parameters)
    }

    /// No label says that these are different tests.
    fn may_be(&self, other: &Self) -> bool {
        let mut labels = self.labels.iter().zip(&other.labels);
        labels.all(|(own, other)| own.is_none() || other.is_none() || own == other)
    }
}

/// The indexes of the stored results that new ones with the same name replace.
/// Of one test it takes those with the same parameters. When there are none, it
/// takes all of them, as some reports have a parameter that is always new.
pub fn replaced(stored: &[Place], new: &[Place]) -> BTreeSet<usize> {
    let mut replaced = BTreeSet::new();
    for new in new {
        let of_test = |(_, old): &(usize, &Place)| old.may_be(new);
        let same = |(_, old): &(usize, &Place)| old.parameters == new.parameters;
        let candidates: Vec<_> = stored.iter().enumerate().filter(of_test).collect();
        let exact = candidates.iter().any(same);
        let chosen = candidates.iter().filter(|old| !exact || same(old));
        replaced.extend(chosen.map(|(index, _)| *index));
    }
    replaced
}

/// Reads the content of a file. The error says what is wrong with it.
pub fn parse(file: &str, content: &[u8]) -> Result<TestResult, &'static str> {
    let cost = cost(content);
    if cost > MAX_COST {
        return Err("the file has too many values");
    }
    let text = String::from_utf8_lossy(content);
    let text = text.trim_start_matches('\u{feff}');
    // Half of a character pair is common in texts that were cut.
    let mut value: Value = serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&without_half_characters(text)))
        .map_err(|_| "the file is not valid JSON, or has too many levels")?;
    without_nul(&mut value);
    let Value::Object(mut result) = value else {
        return Err("the file has no test result");
    };
    let mut warnings = Vec::new();

    let file_name = file.strip_suffix(RESULT).unwrap_or(file);
    let name = text_of(&result, "name").unwrap_or_else(|| file_name.to_owned());
    let status = text_of(&result, "status")
        .unwrap_or_default()
        .to_lowercase();
    let status = STATUSES.iter().find(|known| **known == status);
    let status = status.copied().unwrap_or_else(|| {
        // The database has no such status, and `passed` or `skipped` would hide
        // the test.
        warnings.push("a result has an unknown status and is stored as broken");
        "broken"
    });
    let (start, end) = times(&result);
    let parameters = result.remove("parameters").filter(is_truthy);

    let mut labels = labels_of(result.get("labels"));
    let has = |labels: &[(String, String)], wanted: &str| {
        labels
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(wanted))
    };
    let given = result
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let uuid = database_uuid(given.trim()).unwrap_or_else(|| {
        if !given.trim().is_empty() && !has(&labels, "allureUuid") {
            labels.push(("allureUuid".into(), given.trim().to_owned()));
        }
        Uuid::new_v4().to_string()
    });
    if let Some(id) = text_of(&result, "testCaseId")
        && !has(&labels, "testCaseId")
    {
        labels.push(("testCaseId".into(), id));
    }

    let stored: Value = labels
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    let shown = results::labels(Some(&stored), parameters.as_ref());
    let test_case = results::test_case_id(&shown)
        .filter(|id| id.len() <= MAX_ID && id.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|id| (id.to_owned(), identity(&result, &labels, &name)));

    let mut rows = Rows {
        steps: Vec::new(),
        files: Vec::new(),
        warnings,
    };
    let start_of_result = start.clone();
    rows.add_files(None, result.get_mut("attachments"));
    if let Some(Value::Array(steps)) = result.get_mut("steps") {
        rows.add_steps(None, mem::take(steps), &start_of_result, 1);
    }
    Ok(TestResult {
        name,
        uuid,
        status,
        start,
        end,
        labels,
        parameters,
        test_case,
        steps: rows.steps,
        files: rows.files,
        warnings: rows.warnings,
        cost,
    })
}

struct Rows {
    steps: Vec<Step>,
    files: Vec<FileRef>,
    warnings: Vec<&'static str>,
}

impl Rows {
    fn is_full(&mut self) -> bool {
        let full = self.steps.len() + self.files.len() >= MAX_ROWS;
        if full {
            self.warn("a result has more than 10000 steps and files, the rest is left out");
        }
        full
    }

    fn warn(&mut self, warning: &'static str) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn add_steps(
        &mut self,
        parent: Option<usize>,
        steps: Vec<Value>,
        start_of_parent: &str,
        depth: usize,
    ) {
        if depth > MAX_STEP_DEPTH && !steps.is_empty() {
            self.warn("steps below the 50th level are left out");
            return;
        }
        for step in steps {
            let Value::Object(mut step) = step else {
                continue;
            };
            if self.is_full() {
                return;
            }
            let (start, end) = match step.contains_key("start") || step.contains_key("stop") {
                true => times(&step),
                // Keeps the order of steps without a time.
                false => (start_of_parent.to_owned(), start_of_parent.to_owned()),
            };
            let index = self.steps.len();
            let text = |name, default: &str| text_of(&step, name).unwrap_or_else(|| default.into());
            self.steps.push(Step {
                parent,
                name: text("name", "Unnamed Step"),
                status: text("status", "unknown"),
                stage: text("stage", "finished"),
                start: start.clone(),
                end,
                details: step.get("statusDetails").filter(|v| is_truthy(v)).cloned(),
                parameters: step
                    .remove("parameters")
                    .filter(is_truthy)
                    .unwrap_or(json!([])),
            });
            self.add_files(Some(index), step.get_mut("attachments"));
            if let Some(Value::Array(steps)) = step.get_mut("steps") {
                self.add_steps(Some(index), mem::take(steps), &start, depth + 1);
            }
        }
    }

    fn add_files(&mut self, step: Option<usize>, files: Option<&mut Value>) {
        let Some(Value::Array(files)) = files else {
            return;
        };
        for file in files {
            let Some(file) = file.as_object() else {
                continue;
            };
            if self.is_full() {
                return;
            }
            let source = text_of(file, "source").unwrap_or_default();
            let name = text_of(file, "name").unwrap_or_else(|| "Unnamed Attachment".into());
            let content_type = text_of(file, "type").unwrap_or_default();
            self.files.push(FileRef {
                step,
                content_type: content_type_of(&content_type, &name, &source),
                name,
                source,
            });
        }
    }
}

/// The type that the report gives, or the one that the name of the file means.
pub fn content_type_of(given: &str, name: &str, source: &str) -> String {
    let given = given.trim();
    let known =
        !["", "unknown", "application/octet-stream"].contains(&given.to_lowercase().as_str());
    // The viewer and the storage know a trace by this type.
    if is_trace(name, given, source) {
        return "application/zip".into();
    }
    if known {
        return given.into();
    }
    let names = [source, name].map(str::to_lowercase);
    let extension = names.iter().find_map(|name| {
        let extension = name.rsplit_once('.')?.1;
        TYPES.iter().find(|(known, _)| *known == extension)
    });
    extension
        .map_or("application/octet-stream", |(_, content_type)| content_type)
        .into()
}

const TYPES: &[(&str, &str)] = &[
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("bmp", "image/bmp"),
    ("svg", "image/svg+xml"),
    ("webm", "video/webm"),
    ("mp4", "video/mp4"),
    ("mov", "video/quicktime"),
    ("json", "application/json"),
    ("xml", "application/xml"),
    ("html", "text/html"),
    ("htm", "text/html"),
    ("md", "text/markdown"),
    ("txt", "text/plain"),
    ("log", "text/plain"),
    ("csv", "text/plain"),
];

fn labels_of(labels: Option<&Value>) -> Vec<(String, String)> {
    let labels = labels.and_then(Value::as_array).into_iter().flatten();
    labels
        .filter_map(|label| {
            let name = label.get("name")?.as_str()?.trim();
            let value = plain(label.get("value")?);
            let ours = [ID_STATUS, ID_OWNER]
                .iter()
                .any(|own| name.eq_ignore_ascii_case(own));
            (!name.is_empty() && !value.trim().is_empty() && !ours)
                .then(|| (name.to_owned(), value.into_owned()))
        })
        .collect()
}

/// What makes the test the same one in every run.
fn identity(result: &Map<String, Value>, labels: &[(String, String)], name: &str) -> String {
    let label = labels
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("veriqorn.test.identity"))
        .map(|(_, value)| value.as_str());
    let field = |name: &str| result.get(name).and_then(Value::as_str);
    let identity = [label, field("historyId"), field("fullName"), Some(name)]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|identity| !identity.is_empty())
        .unwrap_or("unnamed-test");
    if identity.chars().count() <= MAX_IDENTITY {
        return identity.to_owned();
    }
    // Two long identities with the same start stay different.
    let hash = hex(digest::digest(&digest::SHA256, identity.as_bytes()).as_ref());
    let start: String = identity
        .chars()
        .take(MAX_IDENTITY - hash.len() - 1)
        .collect();
    format!("{start}-{hash}")
}

pub fn short_name(name: &str) -> String {
    name.trim().chars().take(MAX_IDENTITY).collect()
}

/// A field that is not empty, as text.
fn text_of(object: &Map<String, Value>, name: &str) -> Option<String> {
    let value = object.get(name).filter(|value| is_truthy(value))?;
    let text = plain(value).into_owned();
    (!text.trim().is_empty()).then_some(text)
}

/// `start` and `stop`. When only one is there, the test took no time, and
/// without both it is over now.
fn times(object: &Map<String, Value>) -> (String, String) {
    let [start, stop] = ["start", "stop"].map(|name| moment(object.get(name)));
    let end = stop.or(start).map_or_else(now, to_iso);
    (start.map_or_else(|| end.clone(), to_iso), end)
}

/// Milliseconds since 1970, or an ISO time. Zero means that there is none.
fn moment(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let time = match value? {
        Value::Number(number) => {
            let milliseconds = number.as_f64().filter(|ms| *ms >= 1.0)?;
            DateTime::from_timestamp_millis(milliseconds as i64)?
        }
        Value::String(text) => parse_date_time(text.trim())?,
        _ => return None,
    };
    (1970..=9999).contains(&time.year()).then_some(time)
}

/// The versions that the clients know.
fn database_uuid(text: &str) -> Option<String> {
    let uuid = Uuid::try_parse(text).ok().filter(|_| text.len() == 36)?;
    let known = (1..=5).contains(&uuid.get_version_num()) && uuid.get_variant() == Variant::RFC4122;
    known.then(|| uuid.to_string())
}

/// PostgreSQL cannot store NUL in a text, and cannot read it from JSON.
fn without_nul(value: &mut Value) {
    let repaired = |text: &str| text.replace('\0', "\u{fffd}");
    match value {
        Value::String(text) if text.contains('\0') => *text = repaired(text),
        Value::Array(items) => items.iter_mut().for_each(without_nul),
        Value::Object(fields) => {
            if fields.keys().any(|name| name.contains('\0')) {
                let old = mem::take(fields);
                fields.extend(
                    old.into_iter()
                        .map(|(name, value)| (repaired(&name), value)),
                );
            }
            fields.values_mut().for_each(without_nul);
        }
        _ => {}
    }
}

/// How many bytes the parsed JSON takes at most. A small object takes up to 90
/// times its text, so the length of the file says little.
fn cost(json: &[u8]) -> usize {
    const VALUE: usize = 64;
    const OBJECT: usize = 700;
    let (mut cost, mut quoted, mut escaped) = (json.len(), false, false);
    for byte in json {
        if quoted {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => quoted = true,
            b'{' => cost += OBJECT,
            b'[' | b',' => cost += VALUE,
            _ => {}
        }
    }
    cost
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(value: Value) -> TestResult {
        parse("file-result.json", value.to_string().as_bytes()).unwrap()
    }

    fn labels(result: &TestResult, owner: Option<&str>) -> Value {
        serde_json::from_str(&result.labels_json(owner)).unwrap()
    }

    #[test]
    fn a_result_keeps_what_the_report_says() {
        let uuid = "11111111-1111-4111-8111-111111111111";
        let result = read(json!({
            "uuid": uuid, "name": "pays by card", "status": "failed", "historyId": "h1",
            "start": 1733000000000_i64, "stop": 1733000001500_i64,
            "labels": [{"name": " suite ", "value": "Checkout"}, {"name": "n", "value": 1.0},
                {"name": "", "value": "x"}, {"name": "blank", "value": " "}, {"name": "null", "value": null}, 7],
            "parameters": [{"name": "browser", "value": "x"}],
            "attachments": [{"name": "Log", "source": "1-attachment.txt", "type": "text/plain"}],
            "steps": [
                {"name": "open", "status": "passed", "start": 1733000000100_i64, "stop": 1733000000200_i64,
                 "steps": [{"name": "click", "attachments": [{"source": "2-attachment", "type": "image/png"}]}]},
                {"statusDetails": {"message": "no card"}, "parameters": [{"name": "a", "value": "b"}]}
            ]
        }));
        assert_eq!(
            (result.name.as_str(), result.uuid.as_str()),
            ("pays by card", uuid)
        );
        assert_eq!(result.status, "failed");
        assert_eq!(result.start, "2024-11-30T20:53:20.000Z");
        assert_eq!(result.end, "2024-11-30T20:53:21.500Z");
        assert_eq!(
            labels(&result, None),
            json!([{"name": "suite", "value": "Checkout"}, {"name": "n", "value": "1"}])
        );
        let steps: Vec<_> = result
            .steps
            .iter()
            .map(|s| (s.name.as_str(), s.parent))
            .collect();
        assert_eq!(
            steps,
            [("open", None), ("click", Some(0)), ("Unnamed Step", None)]
        );
        assert_eq!(result.steps[1].start, "2024-11-30T20:53:20.100Z");
        assert_eq!(result.steps[2].start, result.start);
        assert_eq!(result.steps[2].details, Some(json!({"message": "no card"})));
        assert_eq!(
            (&*result.steps[2].status, &*result.steps[2].stage),
            ("unknown", "finished")
        );
        let files: Vec<_> = result
            .files
            .iter()
            .map(|file| (file.step, &*file.name, &*file.content_type, &*file.source))
            .collect();
        assert_eq!(
            files,
            [
                (None, "Log", "text/plain", "1-attachment.txt"),
                (Some(1), "Unnamed Attachment", "image/png", "2-attachment")
            ]
        );
        assert!(result.test_case.is_none() && result.warnings.is_empty());
    }

    #[test]
    fn an_empty_result_has_defaults() {
        let before = now();
        let result =
            read(json!({"uuid": "single-1", "testCaseId": 42, "stop": "2026-01-02T03:04:05Z"}));
        assert_eq!((result.name.as_str(), result.status), ("file", "broken"));
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(result.start, "2026-01-02T03:04:05.000Z");
        assert_eq!(result.end, result.start);
        assert!(Uuid::try_parse(&result.uuid).is_ok());
        assert_eq!(
            labels(&result, None),
            json!([{"name": "allureUuid", "value": "single-1"}, {"name": "testCaseId", "value": "42"}])
        );
        assert_eq!(result.test_case, Some(("42".into(), "file".into())));
        let result = read(json!({}));
        assert!(result.start >= before && result.start == result.end);
        assert_eq!(result.parameters, None);
    }

    #[test]
    fn the_identity_has_an_order_and_fits_its_column() {
        let identity = |mut result: Value| {
            result["testCaseId"] = json!("7");
            read(result).test_case.unwrap().1
        };
        let label = json!([{"name": "Veriqorn.Test.Identity", "value": " a::b "}]);
        assert_eq!(
            identity(json!({"labels": label, "historyId": "h", "fullName": "f"})),
            "a::b"
        );
        assert_eq!(identity(json!({"historyId": " h ", "fullName": "f"})), "h");
        assert_eq!(
            identity(json!({"historyId": 7, "fullName": "f", "name": "n"})),
            "f"
        );
        assert_eq!(identity(json!({"name": "n"})), "n");
        let long = |end: &str| identity(json!({"historyId": format!("{}{end}", "я".repeat(500))}));
        assert_eq!(long("a").chars().count(), MAX_IDENTITY);
        assert_ne!(long("a"), long("b"));

        for id in ["x7", "", "７", &"7".repeat(129)] {
            assert!(read(json!({"testCaseId": id})).test_case.is_none(), "{id}");
        }
        // Without labels a parameter can have the number.
        let result = read(json!({"parameters": [{"name": "AS_ID", "value": "8"}]}));
        assert_eq!(result.test_case.unwrap().0, "8");
    }

    #[test]
    fn a_report_cannot_say_who_owns_a_number() {
        let result = read(json!({"historyId": "h", "labels": [
            {"name": "AS_ID", "value": "7"},
            {"name": "veriqorn.testCaseId.status", "value": "claimed"},
            {"name": "VERIQORN.testCaseId.owner", "value": "me"}
        ]}));
        let id = json!({"name": "AS_ID", "value": "7"});
        assert_eq!(labels(&result, None), json!([id]));
        let status = |status: &str| json!({"name": ID_STATUS, "value": status});
        assert_eq!(labels(&result, Some("h")), json!([id, status("claimed")]));
        let owner = json!({"name": ID_OWNER, "value": "other"});
        assert_eq!(
            labels(&result, Some("other")),
            json!([id, status("conflict"), owner])
        );
    }

    #[test]
    fn hostile_values_do_no_harm() {
        let result = read(json!({
            "uuid": ["x"], "name": {"a": "\0"}, "status": 7, "start": -5, "stop": 1e300, "labels": {"a": 1},
            "parameters": {"k\0": "v\0"}, "attachments": "x", "steps": [null, 7, "x", [], {
                "name": ["n"], "status": {"s": 1}, "stage": 3, "start": "yesterday", "stop": 9e15,
                "statusDetails": "text\0", "attachments": [null, {"source": 5, "name": false}], "steps": {"a": 1}
            }]
        }));
        assert_eq!(result.name, "{\"a\":\"\u{fffd}\"}");
        assert_eq!(result.parameters, Some(json!({"k\u{fffd}": "v\u{fffd}"})));
        let [step] = &result.steps[..] else {
            panic!("{} steps", result.steps.len());
        };
        assert_eq!(
            (&*step.name, &*step.status, &*step.stage),
            ("[\"n\"]", "{\"s\":1}", "3")
        );
        assert_eq!(step.details, Some(json!("text\u{fffd}")));
        assert!(step.start.starts_with("20") && result.start.starts_with("20"));
        assert_eq!(result.files[0].source, "5");

        let text = parse("a", b"\xef\xbb\xbf{\"name\": \"\\ud83d \xff\"}").unwrap();
        assert_eq!(text.name, "\u{fffd} \u{fffd}");
        for broken in [&b""[..], b"{", b"[]", b"null", b"\"x\"", b"{\"name\": NaN}"] {
            assert!(parse("a", broken).is_err());
        }
        assert!(parse("a", "[".repeat(1 << 20).as_bytes()).is_err());
    }

    #[test]
    fn large_results_are_bounded() {
        let nested = (0..64).fold(json!([]), |steps, _| json!([{"steps": steps}]));
        // More levels than the JSON parser takes.
        assert!(parse("a", json!({"steps": nested}).to_string().as_bytes()).is_err());
        let nested = (0..55).fold(json!([]), |steps, _| json!([{"steps": steps}]));
        let result = read(json!({"steps": nested, "status": "passed"}));
        assert_eq!(result.steps.len(), MAX_STEP_DEPTH);
        assert_eq!(result.warnings, ["steps below the 50th level are left out"]);

        let many = vec![json!({"attachments": [{}]}); MAX_ROWS];
        let result = read(json!({"steps": many, "status": "passed"}));
        assert_eq!(result.steps.len() + result.files.len(), MAX_ROWS);
        assert_eq!(result.warnings.len(), 1);

        // Its text is small, but each object needs much memory.
        let objects = format!("{{\"x\": [{}0]}}", "{\"\":0},".repeat(200_000));
        assert!(objects.len() < 2 << 20);
        assert_eq!(
            parse("a", objects.as_bytes()).err(),
            Some("the file has too many values")
        );
        assert_eq!(cost(br#"{"a\"{": "[,"}"#), 14 + 700);
    }

    #[test]
    fn types_follow_the_report_and_then_the_name() {
        for (given, name, source, expected) in [
            (
                "text/plain",
                "Stack trace",
                "1-attachment.txt",
                "text/plain",
            ),
            ("image/png", "trace", "1-attachment.png", "image/png"),
            ("", "trace", "1-attachment.zip", "application/zip"),
            (
                "application/vnd.allure.playwright-trace",
                "trace",
                "1.zip",
                "application/zip",
            ),
            (
                "application/octet-stream",
                "trace",
                "1-attachment",
                "application/zip",
            ),
            (
                "application/octet-stream",
                "Screen.PNG",
                "1-attachment",
                "image/png",
            ),
            ("unknown", "", "1-attachment.log", "text/plain"),
            ("", "a.html", "1-attachment.json", "application/json"),
            ("", "png", "x", "application/octet-stream"),
            (" Application/PDF ", "", "", "Application/PDF"),
        ] {
            assert_eq!(
                content_type_of(given, name, source),
                expected,
                "{given} {name} {source}"
            );
        }
    }

    #[test]
    fn a_new_result_replaces_the_old_one_of_its_test() {
        let place = |suite: Option<&str>, browser: &str| {
            let suite = suite.map(|suite| json!({"name": "suite", "value": suite}));
            let labels: Vec<Value> = suite.into_iter().collect();
            read(json!({
                "labels": labels, "parameters": [{"name": "browser", "value": browser}]
            }))
            .place()
        };
        let stored = [
            place(Some("Cart"), "x"),
            place(Some("Cart"), "y"),
            place(Some("Search"), "x"),
            place(None, "x"),
        ];
        let of = |new: &[Place]| replaced(&stored, new).into_iter().collect::<Vec<_>>();
        assert_eq!(of(&[place(Some("Cart"), "x")]), [0, 3]);
        assert_eq!(of(&[place(Some("Cart"), "y")]), [1]);
        assert_eq!(of(&[place(Some("Cart"), "z")]), [0, 1, 3]);
        assert_eq!(of(&[place(None, "x")]), [0, 2, 3]);
        assert_eq!(
            of(&[place(Some("Search"), "x"), place(Some("Cart"), "y")]),
            [1, 2, 3]
        );
        assert_eq!(of(&[]), [0_usize; 0]);

        let result = read(json!({
            "labels": [{"name": "suite", "value": "Cart"}, {"name": "host", "value": "1"}],
            "parameters": [{"name": "browser", "value": "x"}]
        }));
        let labels = labels(&result, None);
        assert_eq!(
            Place::stored(Some(&labels), result.parameters.as_ref()),
            stored[0]
        );
    }
}
