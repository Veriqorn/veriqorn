//! Tests with a real PostgreSQL, see `server/testing.rs`, and one with a real
//! MinIO, see `server/storage/tests.rs`. They write test data with the functions
//! that the import uses.

use super::*;
use crate::{
    result_writes::{
        AttachmentContent, INSERT_ATTACHMENT, INSERT_STEP, NewAttachment, ResultInput, StepInput,
        insert_attachment_with, insert_result, insert_step_with,
    },
    server::{
        db::Connection,
        storage::{self, Category, NewContent},
        testing::TestServer,
    },
};
use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    http::{HeaderMap, StatusCode, header},
    routing::post,
};
use std::time::Duration;
use tokio::sync::mpsc;

struct Shop {
    server: TestServer,
    admin: String,
    project: String,
    runs: String,
}

impl Shop {
    async fn open() -> Self {
        Self::over(TestServer::start().await).await
    }

    async fn over(server: TestServer) -> Self {
        let admin = server.admin().await;
        let project = json!({"name": "Shop"});
        let project = server
            .data("POST", "/api/v1/projects", &admin, project)
            .await;
        let project = project["id"].as_str().unwrap().to_owned();
        Self {
            runs: format!("/api/v1/projects/{project}/runs"),
            server,
            admin,
            project,
        }
    }

    async fn member(&self, email: &str, role: &str) -> (i64, String) {
        let (id, token) = self.server.user(&self.admin, email).await;
        let member = json!({"userId": id, "projectRole": role});
        let path = format!("/api/v1/projects/{}/members", self.project);
        self.server.data("POST", &path, &self.admin, member).await;
        (id, token)
    }

    async fn run(&self, body: Value) -> i32 {
        let run = self.server.data("POST", &self.runs, &self.admin, body);
        run.await["id"].as_i64().unwrap() as i32
    }

    async fn get(&self, path: &str) -> Value {
        let path = format!("{}{path}", self.runs);
        self.server
            .data("GET", &path, &self.admin, Value::Null)
            .await
    }

    async fn refused(&self, method: &str, path: &str) -> String {
        let path = format!("{}{path}", self.runs);
        self.server
            .refusal(method, &path, &self.admin, Value::Null)
            .await
    }

    async fn result(&self, run_id: i32, name: &str, uuid: Uuid, status: &str) -> String {
        let result = result(&self.project, run_id, name, uuid, status);
        let db = self.server.database.db().await;
        insert_result(&**db, &result).await.unwrap().unwrap()
    }

    async fn file(&self, path: &str) -> (HeaderMap, Bytes) {
        let path = format!("{}{path}", self.runs);
        let sent = self.server.send("GET", &path, &self.admin, Value::Null);
        let response = sent.await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let headers = response.headers().clone();
        (
            headers,
            to_bytes(response.into_body(), 1 << 20).await.unwrap(),
        )
    }
}

fn result(project: &str, run_id: i32, name: &str, uuid: Uuid, status: &str) -> ResultInput {
    ResultInput {
        project_id: project.into(),
        run_id,
        id: Uuid::new_v4().to_string(),
        uuid: uuid.to_string(),
        name: name.into(),
        status: status.into(),
        start_time: "2026-01-02T03:04:05.100Z".into(),
        end_time: "2026-01-02T03:04:06Z".into(),
        labels_json: json!([{"name": "AS_ID", "value": "7"}]).to_string(),
        parameters_json: Some(json!([{"name": "browser", "value": "x"}]).to_string()),
        time_zone: "UTC".into(),
    }
}

fn step(
    project: &str,
    run_id: i32,
    result_id: &str,
    parent: Option<&str>,
    name: &str,
) -> StepInput {
    StepInput {
        project_id: project.into(),
        run_id,
        result_id: result_id.into(),
        parent_step_id: parent.map(str::to_owned),
        name: name.into(),
        status: "failed".into(),
        stage: "finished".into(),
        start_time: "2026-01-02T03:04:05Z".into(),
        end_time: "2026-01-02T03:04:05Z".into(),
        status_details_json: Some(r#"{"message": "cut \ud83d", "trace": "at x"}"#.into()),
        parameters_json: None,
        time_zone: "UTC".into(),
    }
}

async fn attach(
    db: &Connection,
    place: (&str, i32, &str, Option<&str>),
    file: (&str, &str, &str),
    content: AttachmentContent<'_>,
) -> Option<String> {
    let (project_id, run_id, result_id, step_id) = place;
    let (name, content_type, source) = file;
    let id = Uuid::new_v4().to_string();
    let attachment = NewAttachment {
        id: &id,
        project_id,
        run_id,
        result_id,
        step_id,
        name,
        content_type,
        source,
        content,
    };
    insert_attachment_with(&***db, INSERT_ATTACHMENT, &attachment)
        .await
        .unwrap()
}

fn names(list: &Value) -> Vec<&str> {
    let items = list["items"].as_array().unwrap().iter();
    items.map(|run| run["name"].as_str().unwrap()).collect()
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn runs_are_created_found_and_completed() {
    let shop = Shop::open().await;
    let mut events = shop.server.state.events.subscribe();
    let (_, viewer) = shop.member("viewer@example.test", "viewer").await;
    let new = json!({"name": " Smoke 100% ", "tags": [" a ", "b"], "branch": "main"});
    let refused = shop
        .server
        .refusal("POST", &shop.runs, &viewer, new.clone());
    assert_eq!(refused.await, "403 PROJECT_FORBIDDEN");
    let run = shop.server.data("POST", &shop.runs, &shop.admin, new).await;
    let id = run["id"].as_i64().unwrap() as i32;
    assert_eq!(run["name"], "Smoke 100%");
    assert_eq!(run["status"], "running");
    assert_eq!(run["tags"], json!(["a", "b"]));
    assert_eq!(run["branch"], "main");
    assert_eq!(run["environment"], Value::Null);
    assert_eq!(run["projectId"], shop.project.as_str());
    assert_eq!(run["endTime"], Value::Null);
    assert_eq!(run["stats"]["total"], 0);
    assert_eq!(run["uuid"].as_str().unwrap().len(), 36);
    let started = parse_date_time(run["startTime"].as_str().unwrap()).unwrap();
    assert!((chrono::Utc::now() - started).num_seconds().abs() < 60);
    assert_eq!(shop.get(&format!("/{id}")).await, run);

    let other = shop
        .run(json!({"name": "Smoke 1000", "uuid": "ci-7"}))
        .await;
    for name in ["Nightly", "Weekly"] {
        shop.run(json!({"name": name, "branch": "dev"})).await;
    }
    shop.result(id, "Cart", Uuid::new_v4(), "passed").await;
    shop.result(id, "Pay", Uuid::new_v4(), "passed").await;
    shop.result(id, "Ship", Uuid::new_v4(), "broken").await;

    // The path with a slash is the one of the frontend.
    let list = shop.get("/").await;
    assert_eq!(
        names(&list),
        ["Weekly", "Nightly", "Smoke 1000", "Smoke 100%"]
    );
    assert_eq!(list["total"], 4);
    assert_eq!((&list["page"], &list["limit"]), (&json!(1), &json!(10)));
    assert_eq!(
        list["items"][3]["stats"],
        json!({"total": 3, "passed": 2, "failed": 0, "skipped": 0, "broken": 1, "passRate": 67})
    );
    assert_eq!(list["items"][3]["startTime"], run["startTime"]);
    for (query, expected) in [
        ("search=100%25", vec!["Smoke 100%"]),
        ("search=sMOKE", vec!["Smoke 1000", "Smoke 100%"]),
        ("search=_", vec![]),
        (
            "branch=dev&sortBy=name&sortOrder=asc",
            vec!["Nightly", "Weekly"],
        ),
        ("limit=1&page=2", vec!["Nightly"]),
        ("page=9223372036854775807&limit=100", vec![]),
        ("status=completed", vec![]),
        ("dateFrom=2999-01-01T00:00:00Z", vec![]),
        ("dateTo=2999-01-01T00:00:00Z&search=week", vec!["Weekly"]),
    ] {
        assert_eq!(
            names(&shop.get(&format!("?{query}")).await),
            expected,
            "{query}"
        );
    }
    for query in [
        "limit=101",
        "limit=0",
        "page=x",
        "status=other",
        "sortBy=id",
        "sortOrder=up",
        "dateFrom=2026-01-01",
        "search=%00",
    ] {
        let refused = shop.refused("GET", &format!("?{query}")).await;
        assert_eq!(refused, "400 RUN_VALIDATION", "{query}");
    }
    for body in [
        json!({}),
        json!({"name": " "}),
        json!({"name": "a\0"}),
        json!({"name": "a", "tags": "x"}),
        json!({"name": "a", "tags": ["x", " "]}),
        json!({"name": "a", "uuid": ""}),
        json!([]),
    ] {
        let refused = shop
            .server
            .refusal("POST", &shop.runs, &shop.admin, body.clone());
        assert_eq!(refused.await, "400 RUN_VALIDATION", "{body}");
    }
    for (run, refusal) in [
        ("12abc", "400 RUN_VALIDATION"),
        ("0", "400 RUN_VALIDATION"),
        ("99999999999", "404 RUN_NOT_FOUND"),
        ("999999", "404 RUN_NOT_FOUND"),
    ] {
        for (method, path) in [
            ("GET", ""),
            ("POST", "/complete"),
            ("GET", "/results"),
            ("GET", "/attachments/1"),
        ] {
            let refused = shop.refused(method, &format!("/{run}{path}")).await;
            assert_eq!(refused, refusal, "{method} {run}{path}");
        }
    }

    let complete = format!("{}/{id}/complete", shop.runs);
    let refused = shop.server.refusal("POST", &complete, &viewer, Value::Null);
    assert_eq!(refused.await, "403 PROJECT_FORBIDDEN");
    let send = || {
        shop.server
            .data("POST", &complete, &shop.admin, Value::Null)
    };
    let (done, same) = tokio::join!(send(), send());
    assert_eq!(done["status"], "completed");
    assert!(done["endTime"].as_str().unwrap() >= run["startTime"].as_str().unwrap());
    assert_eq!(done["stats"]["total"], 3);
    // A repeated request changes nothing.
    assert_eq!(same, done);
    assert_eq!(send().await, done);

    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        assert_eq!(event.project_id, shop.project);
        seen.push((event.kind, event.run_id));
    }
    assert_eq!(seen[0], (RunEventKind::Started, id));
    assert_eq!(seen[1], (RunEventKind::Started, other));
    assert_eq!(seen[4..], [(RunEventKind::Finished, id)]);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_project_shows_only_its_own_runs() {
    let shop = Shop::open().await;
    let id = shop.run(json!({"name": "Mine"})).await;
    let result = shop.result(id, "Cart", Uuid::new_v4(), "passed").await;
    let db = shop.server.database.db().await;
    let place = (shop.project.as_str(), id, result.as_str(), None);
    let content = AttachmentContent {
        bytes: Some(b"x"),
        ..Default::default()
    };
    let file = attach(&db, place, ("log", "text/plain", "l.txt"), content).await;
    let file = file.unwrap();
    // A run of an old version. Its tags have no useful form.
    let old: i32 = db
        .query_one(
            r#"INSERT INTO public.test_run (name, status, tags, "projectId")
               VALUES (' ', 'completed', '[" ", 1, "a\u0000", "ok"]', NULL) RETURNING id"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);

    let default = "/api/v1/projects/default/runs";
    let (server, admin) = (&shop.server, &shop.admin);
    let list = server.data("GET", default, admin, Value::Null).await;
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["id"], old);
    assert_eq!(list["items"][0]["tags"], json!(["a\0", "ok"]));
    assert_eq!(list["items"][0]["projectId"], Value::Null);
    for (method, path) in [
        ("GET", String::new()),
        ("GET", "/results".into()),
        ("GET", format!("/attachments/{file}")),
        ("POST", "/complete".into()),
    ] {
        let foreign = format!("{default}/{id}{path}");
        let refused = server.refusal(method, &foreign, admin, Value::Null).await;
        assert_eq!(refused, "404 RUN_NOT_FOUND", "{path}");
        let hidden = shop.refused(method, &format!("/{old}{path}")).await;
        assert_eq!(hidden, "404 RUN_NOT_FOUND", "{path}");
    }
    let (_, stranger) = server.user(admin, "stranger@example.test").await;
    for path in ["", "/results", "/attachments/1"] {
        let path = format!("{}/{id}{path}", shop.runs);
        let refused = server.refusal("GET", &path, &stranger, Value::Null).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
    }

    // The import cannot write into a run of another project either.
    let foreign = super::tests::result("default", id, "Cart", Uuid::new_v4(), "passed");
    assert_eq!(insert_result(&**db, &foreign).await.unwrap(), None);
    let foreign = step("default", id, &result, None, "Open");
    assert_eq!(
        insert_step_with(&**db, INSERT_STEP, &foreign)
            .await
            .unwrap(),
        None
    );
    let place = ("default", id, result.as_str(), None);
    let file = ("log", "text/plain", "l.txt");
    let written = attach(&db, place, file, AttachmentContent::default()).await;
    assert_eq!(written, None);
    let old_result = super::tests::result("default", old, "Old", Uuid::new_v4(), "skipped");
    assert!(insert_result(&**db, &old_result).await.unwrap().is_some());
    let results = format!("{default}/{old}/results");
    let page = server.data("GET", &results, admin, Value::Null).await;
    assert_eq!(page["meta"]["skippedCount"], 1);
    assert_eq!(page["items"][0]["history"].as_array().unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_withdrawn_role_stops_a_started_write() {
    let shop = Shop::open().await;
    let id = shop.run(json!({"name": "Smoke"})).await;
    let ids = format!("/api/v1/projects/{}/test-case-ids", shop.project);
    let (user, token) = shop.member("user@example.test", "maintainer").await;
    for (role, method, path, body) in [
        ("viewer", "POST", shop.runs.clone(), json!({"name": "Late"})),
        (
            "viewer",
            "POST",
            format!("{}/{id}/complete", shop.runs),
            Value::Null,
        ),
        (
            "viewer",
            "POST",
            format!("{ids}/reservations"),
            json!({"testIdentity": "a"}),
        ),
    ] {
        let set = |role: &str| {
            format!(
                r#"UPDATE public.project_membership SET "projectRole" = '{role}' WHERE "userId" = {user}"#
            )
        };
        let db = shop.server.database.db().await;
        db.batch_execute(&set("maintainer")).await.unwrap();
        let refused = shop
            .server
            .refusal_after(&set(role), method, &path, &token, body)
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{path}");
    }
    let list = shop.get("").await;
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["status"], "running");
    let reserved = shop
        .server
        .data("GET", &ids, &shop.admin, Value::Null)
        .await;
    assert_eq!(reserved, json!([]));
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn results_have_their_steps_files_and_history() {
    let shop = Shop::open().await;
    let test = Uuid::new_v4();
    let before = shop.run(json!({"name": "Before"})).await;
    shop.result(before, "Cart", test, "passed").await;
    let id = shop.run(json!({"name": "Now"})).await;
    let result = shop.result(id, "Cart", test, "failed").await;
    let other = shop.result(id, "Pay", Uuid::new_v4(), "passed").await;

    let project = shop.project.as_str();
    let db = shop.server.database.db().await;
    let add = async |parent: Option<&str>, name: &str| {
        let step = step(project, id, &result, parent, name);
        insert_step_with(&**db, INSERT_STEP, &step).await.unwrap()
    };
    let first = add(None, "Open").await.unwrap();
    // They start together, and stay in the order of the report.
    let nested: Vec<String> = (0..20).map(|n| format!("Click {n}")).collect();
    for name in &nested {
        add(Some(&first), name).await.unwrap();
    }
    let unknown = Uuid::new_v4().to_string();
    assert_eq!(add(Some(&unknown), "Lost").await, None);
    let wrong_result = step(project, id, &other, Some(&first), "Lost");
    assert_eq!(
        insert_step_with(&**db, INSERT_STEP, &wrong_result)
            .await
            .unwrap(),
        None
    );

    let of_step = (project, id, result.as_str(), Some(first.as_str()));
    let of_result = (project, id, result.as_str(), None);
    let content = |bytes| AttachmentContent {
        bytes: Some(bytes),
        ..Default::default()
    };
    let trace = ("trace", "application/zip", "trace.zip");
    let trace = attach(&db, of_step, trace, content(b"PK")).await.unwrap();
    let page = ("страница", "text/html", "a/страница.html");
    let page = attach(&db, of_result, page, content(b"<p>")).await.unwrap();
    let empty = ("log", "text/plain", "");
    let empty = attach(&db, of_result, empty, content(b"")).await.unwrap();
    let lost = ("lost", "image/png", "lost.png");
    let lost = attach(&db, of_step, lost, AttachmentContent::default()).await;
    let wrong_step = (project, id, other.as_str(), Some(first.as_str()));
    let refused = attach(&db, wrong_step, ("x", "", ""), content(b"x")).await;
    assert_eq!(refused, None);
    let old: i32 = db
        .query_one(
            r#"INSERT INTO public.test_step_attachment (name, type, source, content, "stepId")
               VALUES ('old', 'text/plain; charset=utf-8', NULL, 'base64:aGVsbG8=', $1::text::uuid)
               RETURNING id"#,
            &[&first],
        )
        .await
        .unwrap()
        .get(0);

    let results = shop.get(&format!("/{id}/results")).await;
    assert_eq!(results["total"], 2);
    assert_eq!(results["meta"]["totalAttachments"], 5);
    let items = results["items"].as_array().unwrap();
    let cart = items.iter().find(|item| item["name"] == "Cart").unwrap();
    assert_eq!(cart["duration"], 900);
    assert_eq!(cart["allureId"], "7");
    assert_eq!(cart["labels"], json!([{"name": "AS_ID", "value": "7"}]));
    assert_eq!(cart["attachments"].as_array().unwrap().len(), 2);
    assert_eq!(cart["diagnostics"]["failedStepName"], "Open");
    assert_eq!(cart["diagnostics"]["message"], "cut \u{fffd}");
    let open = &cart["steps"][0];
    assert_eq!(open["startTime"], "2026-01-02T03:04:05.000Z");
    let children = open["childSteps"].as_array().unwrap().iter();
    let children: Vec<_> = children
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(children, nested);
    assert_eq!(cart["history"].as_array().unwrap().len(), 2);
    assert_eq!(cart["retries"].as_array().unwrap().len(), 1);
    assert_eq!(cart["retries"][0]["testRunId"], before.to_string());

    let files = open["attachments"].as_array().unwrap().iter();
    let link = files
        .clone()
        .find(|file| file["id"] == trace.as_str())
        .unwrap();
    let asset = link["traceAssetUrl"].as_str().unwrap();
    let token = asset
        .strip_prefix("http://localhost:3000/api/v1/public/traces/")
        .unwrap();
    let grant = trace::verify(&shop.server.state.config, token).unwrap();
    assert_eq!((grant.run_id, grant.attachment_id), (id, trace.clone()));
    assert_eq!(files.filter(|file| file["isTrace"] == true).count(), 1);
    let found = attachments::find(&shop.server.state, project, id, &trace).await;
    assert!(found.unwrap().unwrap().is_trace());

    let type_and_name = |headers: &HeaderMap| {
        let text = |name| headers[name].to_str().unwrap().to_owned();
        (
            text(header::CONTENT_TYPE),
            text(header::CONTENT_DISPOSITION),
        )
    };
    let (headers, body) = shop.file(&format!("/{id}/attachments/{page}")).await;
    assert_eq!(body, "<p>");
    let (kind, name) = type_and_name(&headers);
    assert_eq!(kind, "application/octet-stream");
    assert!(
        name.starts_with("attachment; filename=\"a_________.html\"; filename*=UTF-8''a_%D1"),
        "{name}"
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let (headers, body) = shop.file(&format!("/{id}/attachments/{empty}")).await;
    assert_eq!(body, "");
    assert_eq!(
        type_and_name(&headers),
        ("text/plain".into(), "inline; filename=\"log\"".into())
    );
    let (headers, body) = shop.file(&format!("/{id}/attachments/{old}")).await;
    assert_eq!(body, "hello");
    assert_eq!(
        type_and_name(&headers),
        (
            "text/plain; charset=utf-8".into(),
            "inline; filename=\"old\"".into()
        )
    );
    let missing = format!("/{id}/attachments/{}", lost.unwrap());
    assert_eq!(
        shop.refused("GET", &missing).await,
        "404 ATTACHMENT_CONTENT_NOT_FOUND"
    );
    for file in [unknown.as_str(), "0", "x", "%00", "+1", "99999999999"] {
        let refused = shop
            .refused("GET", &format!("/{id}/attachments/{file}"))
            .await;
        assert_eq!(refused, "404 ATTACHMENT_NOT_FOUND", "{file}");
    }
    let refused = shop
        .refused("GET", &format!("/{before}/attachments/{page}"))
        .await;
    assert_eq!(refused, "404 ATTACHMENT_NOT_FOUND");

    for (path, canonical) in [
        (format!("{id}"), RESULTS),
        (format!("{id}/attachments/{page}"), ATTACHMENT),
    ] {
        let path = format!("/api/v1/projects/{project}/results/runs/{path}");
        let response = shop
            .server
            .send("GET", &path, &shop.admin, Value::Null)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["deprecation"], "true");
        assert_eq!(response.headers()["x-veriqorn-canonical-route"], canonical);
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn a_file_comes_from_the_object_storage() {
    let url = std::env::var("VERIQORN_TEST_MINIO_URL").expect("a MinIO");
    let url = url::Url::parse(&url).unwrap();
    let port = url.port_or_known_default().unwrap().to_string();
    let environment = [
        ("MINIO_ENDPOINT", url.host_str().unwrap()),
        ("MINIO_PORT", &port),
        ("MINIO_ACCESS_KEY", url.username()),
        ("MINIO_SECRET_KEY", url.password().unwrap()),
    ];
    let shop = Shop::over(TestServer::start_with(&environment).await).await;
    let id = shop.run(json!({"name": "Smoke"})).await;
    let result = shop.result(id, "Cart", Uuid::new_v4(), "failed").await;

    // This is how the import stores a file.
    let bytes = Bytes::from(vec![7; 300_000]);
    let batch = storage::writer(&shop.server.state).await.unwrap().batch();
    let saved = batch
        .save(NewContent {
            category: Category::Screenshots,
            folder: &format!("{id}/{result}"),
            file_name: "screen.png",
            content_type: "image/png",
            bytes: bytes.clone(),
        })
        .await;
    assert!(saved.location.is_some());
    let mut db = shop.server.database.db().await;
    let transaction = db.transaction().await.unwrap();
    let file = Uuid::new_v4().to_string();
    let attachment = NewAttachment {
        id: &file,
        project_id: &shop.project,
        run_id: id,
        result_id: &result,
        step_id: None,
        name: "Screen",
        content_type: "image/png",
        source: "screen.png",
        content: (&saved).into(),
    };
    let written = insert_attachment_with(&*transaction, INSERT_ATTACHMENT, &attachment)
        .await
        .unwrap();
    assert_eq!(written.as_deref(), Some(file.as_str()));
    batch.commit(transaction).await.unwrap();

    let path = format!("/{id}/attachments/{file}");
    let (headers, body) = shop.file(&path).await;
    assert_eq!(body, bytes);
    assert_eq!(headers[header::CONTENT_LENGTH], "300000");
    assert_eq!(headers[header::CONTENT_TYPE], "image/png");

    let objects = db.transaction().await.unwrap();
    let objects = storage::objects_of_runs(&objects, &[id]).await.unwrap();
    assert_eq!(objects.len(), 1);
    storage::discard(&shop.server.state, objects);
    let mut tries = 0;
    while shop
        .server
        .call(
            "GET",
            &format!("{}{path}", shop.runs),
            &shop.admin,
            Value::Null,
        )
        .await
        .0
        == StatusCode::OK
    {
        tries += 1;
        assert!(tries < 100, "the object stays");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        shop.refused("GET", &path).await,
        "404 ATTACHMENT_CONTENT_NOT_FOUND"
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_failed_import_ends_its_run_without_notifications() {
    let shop = Shop::open().await;
    let id = shop.run(json!({"name": "Smoke"})).await;
    let mut events = shop.server.state.events.subscribe();
    let mut db = shop.server.database.db().await;
    let transaction = db.transaction().await.unwrap();
    let ended = end(&transaction, &shop.project, id, Outcome::Failed)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    let run = ended.announce(&shop.server.state);
    assert_eq!(run["status"], "failed");
    assert_eq!(run, shop.get(&format!("/{id}")).await);
    assert_eq!(events.try_recv().unwrap().kind, RunEventKind::Finished);
    let updated = RunEventKind::Updated;
    shop.server.state.events.publish(updated, &shop.project, id);
    let message = events.try_recv().unwrap().message();
    assert_eq!(message["event"], "testRunUpdated");
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn numbers_of_test_cases_are_reserved() {
    let shop = Shop::open().await;
    let (viewer_id, viewer) = shop.member("viewer@example.test", "viewer").await;
    let path = format!("/api/v1/projects/{}/test-case-ids", shop.project);
    let reserve = format!("{path}/reservations");
    let server = &shop.server;
    let admin = &shop.admin;
    let body = json!({"testIdentity": " cart#add ", "testName": "Add"});
    let refused = server
        .refusal("POST", &reserve, &viewer, body.clone())
        .await;
    assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{viewer_id}");
    let first = server.data("POST", &reserve, admin, body).await;
    assert_eq!(first["testCaseId"], "1");
    assert_eq!(first["testIdentity"], "cart#add");
    assert_eq!(first["status"], "reserved");
    assert_eq!(first["conflictCount"], 0);
    assert!(first["reservedBy"].as_str().unwrap().parse::<i32>().is_ok());
    assert!(first["createdAt"].as_str().unwrap().ends_with('Z'));

    // Reports have brought their own numbers.
    let db = server.database.db().await;
    db.execute(
        r#"INSERT INTO public.test_case_id_registry ("projectId", "testCaseId", "testIdentity", status, "lastSeenAt")
           SELECT $1, n::text, 'from a report', 'claimed', now() FROM generate_series(2, 5000) AS n"#,
        &[&shop.project],
    )
    .await
    .unwrap();
    let body = json!({"testIdentity": "x"});
    let send = || server.data("POST", &reserve, admin, body.clone());
    let (a, b, c) = tokio::join!(send(), send(), send());
    let mut numbers = [a, b, c].map(|row| row["testCaseId"].as_str().unwrap().to_owned());
    numbers.sort();
    assert_eq!(numbers, ["5001", "5002", "5003"]);

    let list = |query: &str| {
        let path = format!("{path}{query}");
        let viewer = &viewer;
        async move { server.data("GET", &path, viewer, Value::Null).await }
    };
    assert_eq!(list("?status=reserved").await.as_array().unwrap().len(), 4);
    assert_eq!(list("?status=").await.as_array().unwrap().len(), 5003);
    for query in ["status=other", "status=reserved%00"] {
        let path = format!("{path}?{query}");
        let refused = server.refusal("GET", &path, &viewer, Value::Null).await;
        assert_eq!(refused, "400 TEST_CASE_ID_VALIDATION");
    }
    for body in [
        json!({}),
        json!({"testIdentity": " "}),
        json!({"testIdentity": "x".repeat(401)}),
        json!({"testIdentity": "x", "testName": ""}),
        json!({"testIdentity": "x\0"}),
    ] {
        let refused = server.refusal("POST", &reserve, admin, body.clone()).await;
        assert_eq!(refused, "400 TEST_CASE_ID_VALIDATION", "{body}");
    }
}

/// A receiver of webhooks on this machine. Paths under `/broken` fail.
async fn receiver() -> (String, mpsc::UnboundedReceiver<Value>) {
    let (sender, received) = mpsc::unbounded_channel();
    let broken = sender.clone();
    let app = Router::new()
        .route(
            "/hook",
            post(move |Json(body): Json<Value>| async move { sender.send(body).unwrap() }),
        )
        .route(
            "/broken",
            post(move |Json(body): Json<Value>| async move {
                broken.send(body).unwrap();
                StatusCode::SERVICE_UNAVAILABLE
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, received)
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_completed_run_is_announced_once() {
    let (origin, mut received) = receiver().await;
    let environment = [
        ("OUTBOUND_ALLOWED_HOSTS", "127.0.0.1"),
        ("OUTBOUND_PRIVATE_ALLOWED_ORIGINS", origin.as_str()),
    ];
    let shop = Shop::over(TestServer::start_with(&environment).await).await;
    let base = format!("/api/v1/projects/{}", shop.project);
    let set = |mode: &str| {
        let rules = json!({"events": ["run-failed", "run-completion"], "deliveryMode": mode,
        "destinations": [
            {"id": "chat", "type": "slack", "url": format!("{origin}/hook")},
            {"id": "down", "url": format!("{origin}/broken")},
            {"id": "blank"},
            {"id": "off", "enabled": false, "url": format!("{origin}/hook")},
        ]});
        let path = format!("{base}/notification-rules");
        let (server, admin) = (&shop.server, &shop.admin);
        async move { server.data("PUT", &path, admin, rules).await }
    };
    let history = async |run: i32, count: usize| loop {
        let path = format!("{base}/notification-deliveries?runId={run}");
        let list = shop
            .server
            .data("GET", &path, &shop.admin, Value::Null)
            .await;
        let list = list.as_array().unwrap().clone();
        assert!(list.len() <= count, "{list:?}");
        if list.len() == count {
            break list;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let wait = Duration::from_secs(30);

    set("summary").await;
    let id = shop.run(json!({"name": "Smoke", "branch": "main"})).await;
    shop.result(id, "Cart", Uuid::new_v4(), "failed").await;
    let complete = format!("/{id}/complete");
    let path = format!("{}{complete}", shop.runs);
    shop.server
        .data("POST", &path, &shop.admin, Value::Null)
        .await;
    let slack = tokio::time::timeout(wait, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        slack["text"],
        "Test run failed: Smoke\nStatus: completed\nPassed: 0/1\nFailed: 1\nBroken: 0\nSkipped: 0\nBranch: main"
    );
    assert_eq!(slack["image"]["mimeType"], "image/svg+xml");
    let webhook = tokio::time::timeout(wait, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(webhook["event"], "run-failed");
    assert_eq!(webhook["run"]["id"], id);
    assert_eq!(webhook["run"]["stats"]["failed"], 1);
    assert_eq!(webhook["chart"]["kind"], "donut");
    let list = history(id, 3).await;
    let of = |name: &str| {
        list.iter()
            .find(|row| row["destinationId"] == name)
            .unwrap()
    };
    assert_eq!(of("chat")["status"], "sent");
    assert_eq!(of("chat")["triggeredBy"], "run-completion");
    assert_eq!(of("chat")["responseCode"], 200);
    assert_eq!(of("down")["errorMessage"], "HTTP 503");
    assert_eq!(of("blank")["status"], "skipped");

    // What has arrived is not sent again, what has failed is.
    let run = shop.get(&format!("/{id}")).await;
    notifications::dispatch(&shop.server.state, &shop.project, run);
    let again = tokio::time::timeout(wait, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again["event"], "run-failed");
    history(id, 5).await;
    assert!(received.try_recv().is_err());

    set("per-test").await;
    let id = shop.run(json!({"name": "Nightly"})).await;
    for name in ["A", "B"] {
        shop.result(id, name, Uuid::new_v4(), "passed").await;
    }
    let path = format!("{}/{id}/complete", shop.runs);
    shop.server
        .data("POST", &path, &shop.admin, Value::Null)
        .await;
    history(id, 9).await;
    let mut texts = Vec::new();
    while let Ok(body) = received.try_recv() {
        if let Some(text) = body["text"].as_str() {
            texts.push(text.lines().next().unwrap().to_owned());
        } else if body["kind"] == "test" {
            assert_eq!(body["test"]["duration"], 900);
        }
    }
    assert_eq!(
        texts,
        [
            "Test 1/2: A",
            "Test 2/2: B",
            "Notification delivery complete: Nightly"
        ]
    );

    // An archived project sends nothing more.
    let archive = format!(
        r#"UPDATE public.project SET "isArchived" = TRUE WHERE id = '{}'"#,
        shop.project
    );
    let db = shop.server.database.db().await;
    db.batch_execute(&archive).await.unwrap();
    let silent = json!({"id": id, "name": "Late", "stats": {}});
    notifications::dispatch(&shop.server.state, &shop.project, silent);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(received.try_recv().is_err());
}
