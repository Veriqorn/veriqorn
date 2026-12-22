mod metrics;

pub(in crate::server) use metrics::MetricsCache;

use crate::server::{
    auth::{
        CurrentUser, ProjectMaintainer, ProjectViewer,
        project::{self, ProjectRole},
    },
    error::HttpError,
    http::{JsonBody, Reply, ok},
    routes::Routes,
    state::ServerState,
    timestamps::now,
    validation,
};
use axum::{
    extract::{Path, State},
    http::Method,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const VISUALIZATIONS: &[&str] = &["stat", "line", "bar", "area", "pie", "table"];
const CODE: &str = "DASHBOARD_VALIDATION";
const INVALID_BODY: &str = "Invalid dashboard payload";

pub fn routes() -> Routes {
    const DASHBOARDS: &str = "/api/v1/projects/{projectId}/dashboards";
    const ITEM: &str = "/api/v1/projects/{projectId}/dashboards/{dashboardId}";
    const METRICS: &str = "/api/v1/projects/{projectId}/dashboard-metrics";
    const META: &str = "/api/v1/projects/{projectId}/dashboard-metrics/meta";
    Routes::default()
        .get(METRICS, metrics::get)
        .get(META, meta)
        .legacy(
            Method::GET,
            "/api/v1/projects/{projectId}/dashboard/metrics",
            METRICS,
            metrics::get,
        )
        .legacy(
            Method::GET,
            "/api/v1/projects/{projectId}/dashboard/meta",
            META,
            meta,
        )
        .get(DASHBOARDS, list)
        .post(DASHBOARDS, create)
        .put(ITEM, update)
        .delete(ITEM, delete)
}

async fn meta(_: ProjectViewer) -> Reply {
    let entries = |values: &[(&str, &str)]| {
        values
            .iter()
            .map(|(id, label)| json!({"id": id, "label": label}))
            .collect::<Vec<_>>()
    };
    ok(json!({
        "visualizations": entries(&[
            ("stat", "Stat"), ("line", "Line"), ("bar", "Bar"), ("area", "Area"),
            ("pie", "Pie"), ("table", "Table")
        ]),
        "dataSources": entries(&[
            ("test-summary", "Test Summary"), ("test-trend", "Test Trend"),
            ("recent-runs", "Recent Runs"), ("pass-rate", "Pass Rate"),
            ("latest-run-status", "Latest Run Status"), ("pass-fail-trend", "Pass/Fail Trend"),
            ("flaky-rate", "Flaky Rate"), ("top-failing-tests", "Top Failing Tests"),
            ("top-failing-suites", "Top Failing Suites")
        ])
    }))
}

async fn list(State(state): State<ServerState>, access: ProjectViewer) -> Result<Reply, HttpError> {
    let role = ProjectRole::Viewer;
    with_dashboards(
        &state,
        &access.project_id,
        &access.user,
        role,
        |dashboards| Ok(json!({"dashboards": dashboards})),
    )
    .await
}

async fn create(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let input = validate_input(&body)?;
    let role = ProjectRole::Maintainer;
    with_dashboards(
        &state,
        &access.project_id,
        &access.user,
        role,
        |dashboards| {
            let index = dashboards.len();
            dashboards.push(
                json!({
                    "id": Uuid::new_v4().to_string(),
                    "name": format!("Dashboard {}", index + 1),
                    "isDefault": false,
                    "order": index,
                    "updatedAt": now(),
                    "widgets": [],
                })
                .as_object()
                .expect("dashboard object")
                .clone(),
            );
            apply_edit(dashboards, index, input);
            Ok(json!({"dashboards": dashboards, "dashboard": dashboards[index]}))
        },
    )
    .await
}

#[derive(Deserialize)]
struct DashboardPath {
    #[serde(rename = "dashboardId")]
    dashboard_id: String,
}

impl DashboardPath {
    fn validated(&self) -> Result<&str, HttpError> {
        let id = self.dashboard_id.trim();
        if id.is_empty() {
            return Err(HttpError::bad_request(CODE, "Invalid dashboard id").with_details(json!([
                {"path": "dashboardId", "code": "too_small", "message": "Too small: expected string to have >=1 characters"}
            ])));
        }
        Ok(id)
    }
}

async fn update(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    Path(path): Path<DashboardPath>,
    body: Result<JsonBody, HttpError>,
) -> Result<Reply, HttpError> {
    let id = path.validated()?;
    let input = validate_input(&body?.0)?;
    let role = ProjectRole::Maintainer;
    with_dashboards(
        &state,
        &access.project_id,
        &access.user,
        role,
        |dashboards| {
            let index = dashboard_index(dashboards, id)?;
            apply_edit(dashboards, index, input);
            Ok(json!({"dashboards": dashboards, "dashboard": dashboards[index]}))
        },
    )
    .await
}

async fn delete(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
    Path(path): Path<DashboardPath>,
) -> Result<Reply, HttpError> {
    let id = path.validated()?;
    let role = ProjectRole::Maintainer;
    with_dashboards(
        &state,
        &access.project_id,
        &access.user,
        role,
        |dashboards| {
            let index = dashboard_index(dashboards, id)?;
            let removed = dashboards.remove(index);
            normalize(dashboards);
            Ok(json!({"dashboards": dashboards, "removed": removed}))
        },
    )
    .await
}

fn dashboard_index(dashboards: &[Map<String, Value>], id: &str) -> Result<usize, HttpError> {
    dashboards
        .iter()
        .position(|dashboard| dashboard.get("id").and_then(Value::as_str) == Some(id))
        .ok_or_else(|| HttpError::not_found("DASHBOARD_NOT_FOUND", "Dashboard not found"))
}

fn apply_edit(dashboards: &mut Vec<Map<String, Value>>, index: usize, input: Map<String, Value>) {
    if input.get("isDefault").and_then(Value::as_bool) == Some(true) {
        for dashboard in dashboards.iter_mut() {
            dashboard.insert("isDefault".to_owned(), json!(false));
        }
    }
    let dashboard = &mut dashboards[index];
    dashboard.extend(input);
    dashboard.insert("updatedAt".to_owned(), json!(now()));
    normalize(dashboards);
}

async fn with_dashboards(
    state: &ServerState,
    project_id: &str,
    user: &CurrentUser,
    role: ProjectRole,
    edit: impl FnOnce(&mut Vec<Map<String, Value>>) -> Result<Value, HttpError> + Send,
) -> Result<Reply, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    // A role can be withdrawn after the request was let in, so a change checks
    // it again. A list stores at most the first dashboard of the caller.
    if role == ProjectRole::Viewer {
        project::lock_active(&transaction, project_id).await?;
    } else {
        project::confirm_active(&transaction, user, project_id, role).await?;
    }
    let key = format!("dashboards:{project_id}:{}", user.id);
    // Serialize first access as well as edits. There may be no settings row yet.
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await?;
    let raw = transaction
        .query_opt(
            "SELECT value FROM settings WHERE key = $1 FOR UPDATE",
            &[&key],
        )
        .await?
        .map(|row| row.get::<_, String>(0));
    let original = raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let mut dashboards = original
        .as_ref()
        .and_then(|state| state["dashboards"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_object().cloned())
        .collect::<Vec<_>>();
    normalize(&mut dashboards);
    let result = edit(&mut dashboards)?;
    let stored = json!({"dashboards": dashboards});
    if original.as_ref() != Some(&stored) {
        transaction
            .execute(
                r#"INSERT INTO settings (key, value) VALUES ($1, $2)
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, "updatedAt" = now()"#,
                &[&key, &stored.to_string()],
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(ok(result))
}

fn normalize(dashboards: &mut Vec<Map<String, Value>>) {
    if dashboards.is_empty() {
        dashboards.push(default_dashboard());
        return;
    }
    let default = dashboards
        .iter()
        .position(|item| item.get("isDefault").and_then(Value::as_bool) == Some(true))
        .unwrap_or_default();
    for (index, item) in dashboards.iter_mut().enumerate() {
        item.insert("isDefault".to_owned(), json!(index == default));
        if !item.get("order").is_some_and(Value::is_number) {
            item.insert("order".to_owned(), json!(index));
        }
    }
}

fn default_dashboard() -> Map<String, Value> {
    let mut value = json!({
        "id": Uuid::new_v4().to_string(),
        "name": "Default Dashboard",
        "isDefault": true,
        "order": 0,
        "updatedAt": now(),
        "widgets": [
            {
                "id": Uuid::new_v4().to_string(), "title": "Test Summary", "visualization": "stat",
                "dataSource": "test-summary", "layout": {"x": 0, "y": 0, "w": 4, "h": 2}
            },
            {
                "id": Uuid::new_v4().to_string(), "title": "Test Results Trend", "visualization": "line",
                "dataSource": "pass-fail-trend", "layout": {"x": 4, "y": 0, "w": 8, "h": 4}
            }
        ]
    });
    std::mem::take(value.as_object_mut().expect("dashboard object"))
}

fn validate_input(body: &Value) -> Result<Map<String, Value>, HttpError> {
    validation::check(body, CODE, INVALID_BODY, |fields| {
        let mut input = Map::new();
        if let Some(name) = fields.text("name").trim().min(1).optional() {
            input.insert("name".to_owned(), json!(name));
        }
        if let Some(default) = fields.boolean("isDefault") {
            input.insert("isDefault".to_owned(), json!(default));
        }
        if let Some(order) = fields.nonnegative_integer("order", false) {
            input.insert("order".to_owned(), order);
        }
        if let Some(widgets) = fields.array("widgets") {
            let widgets = widgets
                .iter()
                .enumerate()
                .filter_map(|(index, widget)| {
                    fields.nested(&format!("widgets.{index}"), validate_widget(widget))
                })
                .collect::<Vec<_>>();
            input.insert("widgets".to_owned(), Value::Array(widgets));
        }
        input
    })
}

fn validate_widget(widget: &Value) -> Result<Value, HttpError> {
    validation::check(widget, CODE, INVALID_BODY, |fields| {
        let mut output = json!({
            "dataSource": fields.text("dataSource").trim().min(1).required(),
            "id": fields.text("id").trim().min(1).required(),
            "title": fields.text("title").trim().min(1).required(),
            "visualization": fields.required_one_of("visualization", VISUALIZATIONS),
        });
        if fields.object("layout").is_some() {
            let layout = validation::check(&widget["layout"], CODE, INVALID_BODY, |layout| {
                ["x", "y", "w", "h"]
                    .into_iter()
                    .filter_map(|key| {
                        layout
                            .nonnegative_integer(key, true)
                            .map(|value| (key.to_owned(), value))
                    })
                    .collect::<Map<_, _>>()
            });
            if let Some(layout) = fields.nested("layout", layout) {
                output["layout"] = Value::Object(layout);
            }
        }
        if let Some(options) = fields.object("options") {
            output["options"] = json!(options);
        }
        output
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn each_user_keeps_dashboards_and_sees_project_metrics() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let project_id = project["id"].as_str().unwrap().to_owned();
        let path = format!("/api/v1/projects/{project_id}");
        let dashboards = format!("{path}/dashboards");
        let member = json!({"userId": id, "projectRole": "viewer"});
        server
            .data("POST", &format!("{path}/members"), &admin, member)
            .await;

        let first = server.data("GET", &dashboards, &admin, Value::Null).await;
        assert_eq!(
            server.data("GET", &dashboards, &admin, Value::Null).await,
            first
        );
        let own = server.data("GET", &dashboards, &user, Value::Null).await;
        assert_ne!(own["dashboards"][0]["id"], first["dashboards"][0]["id"]);
        let refused = server.refusal("POST", &dashboards, &user, json!({})).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");

        let created = server
            .data("POST", &dashboards, &admin, json!({"isDefault": true}))
            .await;
        assert_eq!(created["dashboard"]["name"], "Dashboard 2");
        assert_eq!(created["dashboards"][0]["isDefault"], false);
        let item = format!(
            "{dashboards}/{}",
            created["dashboard"]["id"].as_str().unwrap()
        );
        let updated = server
            .data("PUT", &item, &admin, json!({"name": " Release "}))
            .await;
        assert_eq!(updated["dashboard"]["name"], "Release");
        let removed = server.data("DELETE", &item, &admin, Value::Null).await;
        assert_eq!(removed["removed"]["name"], "Release");
        assert_eq!(removed["dashboards"][0]["isDefault"], true);
        let refused = server.refusal("DELETE", &item, &admin, Value::Null).await;
        assert_eq!(refused, "404 DASHBOARD_NOT_FOUND");

        let db = server.database.db().await;
        db.execute(
            r#"INSERT INTO test_run (name, status, tags, branch, "projectId", "startTime")
               VALUES ('nightly', 'completed', '["Smoke"]', 'main', $1, '2026-01-02 23:59:59.999')"#,
            &[&project_id],
        )
        .await
        .unwrap();
        db.execute(
            r#"INSERT INTO test_result (name, status, "startTime", "endTime", "testRunId")
               SELECT sample.name, sample.status::test_result_status_enum,
                      sample.started::timestamp, sample.started::timestamp, run.id
               FROM test_run AS run, (VALUES
                   ('cart::adds', 'passed', '2026-01-02 10:00:00'),
                   ('cart::adds', 'failed', '2026-01-02 11:00:00'),
                   ('cart::pays', 'broken', '2026-01-02 12:00:00')
               ) AS sample(name, status, started)
               WHERE run."projectId" = $1"#,
            &[&project_id],
        )
        .await
        .unwrap();

        let query = "dateFrom=2026-01-02&dateTo=2026-01-02&tags=smoke&branch=MAIN";
        let metrics_path = format!("{path}/dashboard-metrics?{query}");
        let metrics = server.data("GET", &metrics_path, &user, Value::Null).await;
        assert_eq!(metrics["cache"]["hit"], false);
        assert_eq!(metrics["summary"]["totalRuns"], 1);
        assert_eq!(metrics["summary"]["totalTests"], 3);
        assert_eq!(metrics["summary"]["passRate"], 33.3);
        assert_eq!(metrics["passFailTrend"][0]["date"], "2026-01-02");
        assert_eq!(metrics["flakyRate"]["flakyTests"], 1);
        assert_eq!(metrics["topFailingTests"][0]["name"], "cart::adds");
        assert_eq!(metrics["topFailingTests"][0]["lastStatus"], "failed");
        assert_eq!(
            metrics["topFailingTests"][0]["lastRunAt"],
            "2026-01-02T11:00:00.000Z"
        );
        assert_eq!(
            metrics["topFailingSuites"][0],
            json!({"name": "cart", "failures": 2, "tests": 2})
        );
        let cached = server.data("GET", &metrics_path, &user, Value::Null).await;
        assert_eq!(cached["cache"]["hit"], true);

        // A date that PostgreSQL cannot hold is ignored like any other bad date.
        let wide = format!("{path}/dashboard/metrics?dateFrom=0000-01-01&dateTo=9999-12-31");
        let metrics = server.data("GET", &wide, &user, Value::Null).await;
        assert_eq!(metrics["summary"]["totalRuns"], 1);
        let meta = server
            .data(
                "GET",
                &format!("{path}/dashboard-metrics/meta"),
                &user,
                Value::Null,
            )
            .await;
        assert_eq!(meta["visualizations"].as_array().unwrap().len(), 6);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let path = format!("/api/v1/projects/{}", project["id"].as_str().unwrap());
        let dashboards = format!("{path}/dashboards");
        let member = json!({"userId": id, "projectRole": "maintainer"});
        let members = format!("{path}/members");
        server.data("POST", &members, &admin, member).await;
        let withdraw = format!(r#"DELETE FROM public.project_membership WHERE "userId" = {id}"#);
        let refused = server
            .refusal_after(&withdraw, "POST", &dashboards, &user, json!({}))
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let db = server.database.db().await;
        let stored: i64 = db
            .query_one(
                "SELECT count(*) FROM public.settings WHERE key LIKE 'dashboards:%'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(stored, 0);
    }

    #[test]
    fn validates_and_trims_widget_fields_with_nested_error_paths() {
        let mut body = json!({"widgets": [{
            "id": " id ", "title": " Example ", "dataSource": " example ",
            "visualization": "bar", "layout": {"x": 0, "y": 1, "w": 2, "h": -1},
        }]});
        let error = validate_input(&body).unwrap_err();
        assert_eq!(error.code, CODE);
        assert_eq!(error.details.unwrap()[0]["path"], "widgets.0.layout.h");
        body["widgets"][0]["layout"]["h"] = json!(3);
        let valid = validate_input(&body).unwrap();
        assert_eq!(valid["widgets"][0]["title"], "Example");
    }

    #[test]
    fn removing_a_default_promotes_the_next_dashboard() {
        let mut dashboards = vec![default_dashboard(), default_dashboard()];
        dashboards[1].insert("isDefault".into(), json!(false));
        dashboards.remove(0);
        normalize(&mut dashboards);
        assert_eq!(dashboards[0]["isDefault"], true);
        dashboards.clear();
        normalize(&mut dashboards);
        assert_eq!(dashboards[0]["widgets"].as_array().unwrap().len(), 2);
    }
}
