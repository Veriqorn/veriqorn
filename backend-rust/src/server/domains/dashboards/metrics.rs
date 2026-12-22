use super::CODE;
use crate::server::{
    auth::{ProjectViewer, project::DEFAULT_PROJECT_ID},
    error::HttpError,
    http::{Reply, ok},
    state::ServerState,
    timestamps::publish,
    validation,
};
use axum::{extract::State, http::Uri};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tokio_postgres::Row;

const TTL_SECONDS: u64 = 60;
const MAX_CACHED_QUERIES: usize = 256;
const INVALID_QUERY: &str = "Invalid dashboard metrics query";

#[derive(Default)]
pub(in crate::server) struct MetricsCache(Mutex<HashMap<String, Entry>>);

#[derive(Clone)]
struct Entry {
    inserted: Instant,
    generated_at: DateTime<Utc>,
    data: Value,
}

impl MetricsCache {
    fn entries(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn get(&self, key: &str) -> Option<Entry> {
        self.entries()
            .get(key)
            .filter(|entry| entry.inserted.elapsed() < Duration::from_secs(TTL_SECONDS))
            .cloned()
    }

    fn store(&self, key: String, value: Entry) {
        let mut entries = self.entries();
        entries.retain(|_, entry| entry.inserted.elapsed() < Duration::from_secs(TTL_SECONDS));
        if entries.len() >= MAX_CACHED_QUERIES
            && !entries.contains_key(&key)
            && let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted)
                .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        }
        if entries
            .get(&key)
            .is_none_or(|entry| entry.inserted < value.inserted)
        {
            entries.insert(key, value);
        }
    }
}

impl Entry {
    fn reply(mut self, key: &str, hit: bool) -> Reply {
        let iso = |value: DateTime<Utc>| value.to_rfc3339_opts(SecondsFormat::Millis, true);
        self.data["cache"] = json!({
            "key": key,
            "hit": hit,
            "generatedAt": iso(self.generated_at),
            "expiresAt": iso(self.generated_at + chrono::Duration::seconds(TTL_SECONDS as i64)),
            "ttlSeconds": TTL_SECONDS,
        });
        ok(self.data)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Filters {
    #[serde(skip_serializing_if = "Option::is_none")]
    date_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    tags: Vec<String>,
}

impl Filters {
    fn parse(uri: &Uri) -> Result<(Self, bool), HttpError> {
        // Bun preserves repeated fields as arrays, which the scalar schema rejects.
        let mut query = Map::new();
        for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
        {
            query
                .entry(key.into_owned())
                .and_modify(|slot| *slot = json!([]))
                .or_insert_with(|| json!(value));
        }
        if query.get("refresh").is_some_and(Value::is_array) {
            return Err(HttpError::bad_request(CODE, INVALID_QUERY).with_details(json!([
                {"path": "refresh", "code": "invalid_type", "message": "Invalid input: expected boolean, received array"}
            ])));
        }
        validation::check(&Value::Object(query), CODE, INVALID_QUERY, |fields| {
            let mut text = |name| {
                fields
                    .text(name)
                    .trim()
                    .optional()
                    .filter(|value| !value.is_empty())
            };
            let date_from = text("dateFrom");
            let date_to = text("dateTo");
            let branch = text("branch");
            let environment = text("environment");
            let status = text("status").map(|value| value.to_lowercase());
            let mut seen = HashSet::new();
            let tags = text("tags")
                .unwrap_or_default()
                .split(',')
                .map(|tag| tag.trim().to_lowercase())
                .filter(|tag| !tag.is_empty() && seen.insert(tag.clone()))
                .collect();
            let refresh = fields.query_flag("refresh").unwrap_or_default();
            (
                Self {
                    date_from,
                    date_to,
                    branch,
                    environment,
                    status,
                    tags,
                },
                refresh,
            )
        })
    }
}

pub(super) async fn get(
    State(state): State<ServerState>,
    access: ProjectViewer,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let (filters, refresh) = Filters::parse(&uri)?;
    let project = &access.project_id;
    let user = access.user.id;
    let filter_key = serde_json::to_string(&filters).map_err(HttpError::internal)?;
    let key = format!("dashboard-metrics:{project}:{user}:{filter_key}");
    if !refresh && let Some(entry) = state.dashboard_metrics.get(&key) {
        return Ok(entry.reply(&key, true));
    }
    let from = filters
        .date_from
        .as_deref()
        .and_then(parse_date)
        .map(format_date);
    let to = filters
        .date_to
        .as_deref()
        .and_then(parse_date)
        .and_then(|date| date.date().succ_opt())
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .filter(in_database_range)
        .map(format_date);
    for text in [&filters.branch, &filters.environment, &filters.status]
        .into_iter()
        .flatten()
        .chain(&filters.tags)
    {
        if text.contains('\0') {
            return Err(HttpError::bad_request(CODE, INVALID_QUERY));
        }
    }
    let inserted = Instant::now();
    let generated_at = Utc::now();
    let rows = state
        .db()
        .await?
        .query(
            METRICS_SQL,
            &[
                &project,
                &from,
                &to,
                &filters.branch,
                &filters.environment,
                &filters.status,
                &filters.tags,
                &(project == DEFAULT_PROJECT_ID),
            ],
        )
        .await?;
    let entry = Entry {
        inserted,
        generated_at,
        data: aggregate(&filters, rows),
    };
    state.dashboard_metrics.store(key.clone(), entry.clone());
    Ok(entry.reply(&key, false))
}

fn parse_date(value: &str) -> Option<NaiveDateTime> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.naive_utc())
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
        })
        .or_else(|| value.parse::<NaiveDateTime>().ok())
        .or_else(|| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M").ok())
        .filter(in_database_range)
}

/// Years that PostgreSQL reads from an ISO timestamp.
fn in_database_range(date: &NaiveDateTime) -> bool {
    (1..=9999).contains(&date.year())
}

fn format_date(value: NaiveDateTime) -> String {
    value.and_utc().to_rfc3339_opts(SecondsFormat::Millis, true)
}

const METRICS_SQL: &str = r#"
    WITH runs AS (
        SELECT id, COALESCE(to_char("startTime", 'YYYY-MM-DD'), 'unknown') AS day
        FROM public.test_run AS run
        WHERE (run."projectId" = $1 OR ($8 AND run."projectId" IS NULL))
          AND ($2::text IS NULL OR run."startTime" >= $2::text::timestamp)
          AND ($3::text IS NULL OR run."startTime" < $3::text::timestamp)
          AND ($4::text IS NULL OR lower(run.branch) = lower($4))
          AND ($5::text IS NULL OR lower(run.environment) = lower($5))
          AND ($6::text IS NULL OR lower(run.status) = $6)
          AND (cardinality($7::text[]) = 0 OR EXISTS (
              SELECT 1 FROM unnest($7::text[]) AS tags(tag)
              WHERE strpos(lower(run.tags::text), tag) > 0
          ))
    )
    SELECT day, result.name, result.status::text, COUNT(result.id),
           to_char(max(result."startTime"), 'YYYY-MM-DD"T"HH24:MI:SS.MS') AS latest,
           (SELECT count(*) FROM runs) AS run_count
    FROM runs LEFT JOIN public.test_result AS result ON result."testRunId" = runs.id
    GROUP BY day, result.name, result.status
"#;

#[derive(Clone, Copy)]
enum Status {
    Passed,
    Failed,
    Skipped,
    Broken,
}

impl Status {
    fn parse(status: &str) -> Self {
        match status {
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "skipped" => Self::Skipped,
            _ => Self::Broken,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Broken => "broken",
        }
    }
}

#[derive(Default, Serialize)]
struct Counts {
    passed: i64,
    failed: i64,
    skipped: i64,
    broken: i64,
    total: i64,
}

impl Counts {
    fn add(&mut self, status: Status, count: i64) {
        self.total += count;
        match status {
            Status::Passed => self.passed += count,
            Status::Failed => self.failed += count,
            Status::Skipped => self.skipped += count,
            Status::Broken => self.broken += count,
        }
    }

    fn failures(&self) -> i64 {
        self.failed + self.broken
    }
}

#[derive(Default)]
struct TestHistory {
    counts: Counts,
    latest: Option<(String, &'static str)>,
}

#[derive(Default)]
struct Suite {
    tests: usize,
    failures: i64,
}

fn aggregate(filters: &Filters, rows: Vec<Row>) -> Value {
    let total_runs = rows.first().map_or(0_i64, |row| row.get("run_count"));
    let mut summary = Counts::default();
    let mut trend = BTreeMap::<String, Counts>::new();
    let mut tests = HashMap::<String, TestHistory>::new();
    for row in rows {
        let point = trend.entry(row.get("day")).or_default();
        let Some(name) = row.get::<_, Option<&str>>(1) else {
            continue;
        };
        let name = match name.trim() {
            "" => "Unnamed test",
            name => name,
        };
        let status = Status::parse(row.get(2));
        let count = row.get(3);
        summary.add(status, count);
        point.add(status, count);
        let history = tests.entry(name.to_owned()).or_default();
        history.counts.add(status, count);
        let latest: String = row.get("latest");
        let sample = (latest, status.label());
        if history
            .latest
            .as_ref()
            .is_none_or(|current| current < &sample)
        {
            history.latest = Some(sample);
        }
    }
    let tracked_tests = tests.len();
    let mut flaky_tests = 0;
    let mut top_tests = Vec::new();
    let mut suites = HashMap::<String, Suite>::new();
    for (name, history) in tests {
        let failures = history.counts.failures();
        let suite = suites.entry(suite_name(&name).to_owned()).or_default();
        suite.tests += 1;
        suite.failures += failures;
        if failures > 0 {
            let flaky = history.counts.passed > 0;
            flaky_tests += i64::from(flaky);
            let (timestamp, status) = history.latest.expect("results have a start time");
            let item = json!({
                "name": name,
                "failures": failures,
                "flakyRuns": if flaky { failures } else { 0 },
                "lastStatus": status,
                "lastRunAt": timestamp,
            });
            top_tests.push((failures, name, item));
        }
    }
    let top_suites = suites
        .into_iter()
        .filter(|(_, suite)| suite.failures > 0)
        .map(|(name, suite)| {
            let item = json!({"name": name, "failures": suite.failures, "tests": suite.tests});
            (suite.failures, name, item)
        })
        .collect();
    let trend = trend
        .into_iter()
        .map(|(date, counts)| {
            let mut point = json!(counts);
            point["date"] = json!(date);
            point
        })
        .collect::<Vec<_>>();
    json!({
        "filters": filters,
        "summary": {
            "totalRuns": total_runs,
            "totalTests": summary.total,
            "passed": summary.passed,
            "failed": summary.failed,
            "skipped": summary.skipped,
            "broken": summary.broken,
            "passRate": percentage(summary.passed, summary.total)
        },
        "passFailTrend": trend,
        "flakyRate": {
            "percentage": percentage(flaky_tests, tracked_tests as i64),
            "flakyTests": flaky_tests,
            "trackedTests": tracked_tests
        },
        "topFailingTests": publish(top_five(top_tests), &["lastRunAt"]),
        "topFailingSuites": top_five(top_suites),
    })
}

fn suite_name(test: &str) -> &str {
    ["::", " > ", "."]
        .iter()
        .find_map(|separator| test.rsplit_once(separator))
        .map(|(suite, _)| suite)
        .filter(|suite| !suite.is_empty())
        .unwrap_or("General")
}

fn top_five(mut entries: Vec<(i64, String, Value)>) -> Value {
    entries.sort_by(|(a, name_a, _), (b, name_b, _)| {
        b.cmp(a)
            .then_with(|| name_a.to_lowercase().cmp(&name_b.to_lowercase()))
            .then_with(|| name_b.cmp(name_a))
    });
    Value::Array(
        entries
            .into_iter()
            .take(5)
            .map(|(_, _, value)| value)
            .collect(),
    )
}

fn percentage(count: i64, total: i64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    ((count as f64 / total as f64) * 1_000.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_uses_normalized_filters_in_contract_order() {
        let uri =
            "/?tags=SMOKE%2C+smoke%2Cregression&refresh=force&status=FAILED&dateTo=2026-01-02"
                .parse()
                .unwrap();
        let (filters, refresh) = Filters::parse(&uri).unwrap();
        assert!(refresh);
        assert_eq!(
            serde_json::to_string(&filters).unwrap(),
            r#"{"dateTo":"2026-01-02","status":"failed","tags":["smoke","regression"]}"#
        );
        assert!(Filters::parse(&"/?tags=a&tags=b".parse().unwrap()).is_err());
    }

    #[test]
    fn suite_name_respects_separator_precedence() {
        assert_eq!(
            suite_name("Example.test.ts > suite > test"),
            "Example.test.ts > suite"
        );
        assert_eq!(suite_name("org.example.Suite::test"), "org.example.Suite");
        assert_eq!(suite_name("test"), "General");
    }
}
