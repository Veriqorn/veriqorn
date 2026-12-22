//! Tests with a real PostgreSQL, see `server/testing.rs`, and with a real MinIO,
//! see `server/storage/tests.rs`.

use super::{
    marks::{Kind, Mark},
    pipeline::{self, give_up, sweep},
    slots::PARALLEL,
    zip::write::{self, File},
    *,
};
use crate::server::{
    db::Connection,
    events::{RunEvent, RunEventKind},
    storage::{self, ObjectLocation},
    testing::TestServer,
};
use axum::body::{Body, to_bytes};
use tokio::{sync::broadcast::Receiver, time::sleep};
use uuid::Uuid;

const FORM: &str = "multipart/form-data; boundary=form-end";
const WAIT: Duration = Duration::from_secs(30);

/// The body of an upload.
#[derive(Clone, Default)]
struct Upload(Vec<u8>);

impl Upload {
    fn text(mut self, name: &str, value: &str) -> Self {
        let part = format!(
            "--form-end\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        );
        self.0.extend(part.as_bytes());
        self
    }

    fn file(mut self, name: &str, content: impl AsRef<[u8]>) -> Self {
        let head = format!(
            "--form-end\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n"
        );
        self.0.extend(head.as_bytes());
        self.0.extend(content.as_ref());
        self.0.extend(b"\r\n");
        self
    }

    fn body(&self) -> Body {
        Body::from([&self.0[..], b"--form-end--\r\n"].concat())
    }
}

fn upload() -> Upload {
    Upload::default()
}

/// The file of a passed test.
fn test(name: &str) -> String {
    json!({"name": name, "status": "passed", "start": 1_767_322_000_000_i64, "stop": 1_767_322_001_000_i64})
        .to_string()
}

struct Shop {
    server: TestServer,
    admin: String,
    project: String,
    jobs: String,
}

impl Shop {
    async fn open(environment: &[(&str, &str)]) -> Self {
        let server = TestServer::start_with(environment).await;
        let admin = server.admin().await;
        let new = json!({"name": "Shop"});
        let project = server.data("POST", "/api/v1/projects", &admin, new).await;
        let project = project["id"].as_str().unwrap().to_owned();
        Self {
            jobs: format!("/api/v1/projects/{project}/imports/allure-jobs"),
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

    async fn send(&self, path: &str, token: &str, upload: &Upload) -> (StatusCode, Value) {
        self.server.post(path, token, FORM, upload.body()).await
    }

    async fn import(&self, upload: &Upload) -> Value {
        let (status, mut reply) = self.send(&self.jobs, &self.admin, upload).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        reply["data"].take()
    }

    async fn refused(&self, path: &str, token: &str, upload: &Upload) -> String {
        refusal(self.send(path, token, upload).await)
    }

    async fn get(&self, path: &str) -> Value {
        let path = format!("/api/v1/projects/{}/runs{path}", self.project);
        let get = self.server.data("GET", &path, &self.admin, Value::Null);
        get.await
    }

    async fn run(&self, name: &str) -> i64 {
        let path = format!("/api/v1/projects/{}/runs", self.project);
        let new = json!({"name": name});
        let run = self.server.data("POST", &path, &self.admin, new).await;
        run["id"].as_i64().unwrap()
    }

    /// The names of the results of a run, in order.
    async fn names(&self, run: i64) -> Vec<String> {
        let sql = r#"SELECT name FROM public.test_result WHERE "testRunId" = $1 ORDER BY name"#;
        let rows = self.db().await.query(sql, &[&(run as i32)]).await.unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }

    /// The content of a file, or `None` when the run does not have it.
    async fn content(&self, run: i64, attachment: &Value) -> Option<Vec<u8>> {
        let id = attachment["id"].as_str().unwrap();
        let path = format!(
            "/api/v1/projects/{}/runs/{run}/attachments/{id}",
            self.project
        );
        let get = self.server.send("GET", &path, &self.admin, Value::Null);
        let response = get.await;
        let found = response.status() == StatusCode::OK;
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        found.then(|| body.to_vec())
    }

    async fn db(&self) -> Connection {
        self.server.database.db().await
    }

    async fn count(&self, table: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM public.{table}");
        self.db().await.query_one(&sql, &[]).await.unwrap().get(0)
    }

    /// Makes imports of a test with this number wait in the middle of a part,
    /// until the statement is rolled back.
    async fn claim_number(&self, id: &str) {
        let sql = r#"
            INSERT INTO public.test_case_id_registry
                ("projectId", "testCaseId", "testIdentity", status, "lastSeenAt")
            VALUES ($1, $2, 'x', 'claimed', now())
        "#;
        let db = self.db().await;
        db.execute(sql, &[&self.project, &id]).await.unwrap();
    }
}

const LOCK_NUMBERS: &str = "SELECT 1 FROM public.test_case_id_registry FOR UPDATE";

fn refusal((status, reply): (StatusCode, Value)) -> String {
    assert!(!status.is_success(), "{reply}");
    let code = reply["error"]["code"].as_str().unwrap_or_default();
    format!("{} {code}", status.as_u16())
}

async fn next(events: &mut Receiver<RunEvent>) -> (RunEventKind, i64) {
    let event = timeout(WAIT, events.recv()).await.unwrap().unwrap();
    (event.kind, event.run_id.into())
}

fn id_of(import: &Value) -> i64 {
    import["testRun"]["id"].as_i64().unwrap()
}

fn item<'a>(list: &'a Value, name: &str) -> &'a Value {
    let mut items = list.as_array().unwrap().iter();
    items
        .find(|item| item["name"] == name)
        .unwrap_or_else(|| panic!("{name}: {list}"))
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn every_path_imports_a_report() {
    let shop = Shop::open(&[]).await;
    let (jobs, admin) = (shop.jobs.as_str(), shop.admin.as_str());
    let old = |name: &str| jobs.replace("allure-jobs", &format!("allure/{name}"));
    let archive = write::archive(&[File::new(
        "allure-results/a-result.json",
        test("A").as_bytes(),
    )]);
    let fields = || {
        let fields = upload().text("branch", "main").text("commit", " c0ffee ");
        fields
            .text("environment", "stage")
            .text("tags", r#"[" a ", "", 1, "b"]"#)
    };
    let one = fields().file("a-result.json", test("A"));
    let two = one.clone().file("b-result.json", test("B"));
    let zip = fields().file("results.zip", &archive);
    let in_project = |upload: &Upload| upload.clone().text("projectId", &shop.project);
    for (path, body, kind, name) in [
        (
            jobs.to_owned(),
            one.clone(),
            "uploaded_file",
            "Imported Run",
        ),
        (
            jobs.to_owned(),
            two.clone(),
            "uploaded_batch",
            "Imported Run",
        ),
        (jobs.to_owned(), zip.clone(), "ci_archive", "CI Run"),
        (old("files"), one.clone(), "uploaded_file", "Imported Run"),
        (
            old("batch-files"),
            two.clone(),
            "uploaded_batch",
            "Imported Run",
        ),
        (old("ci-zip"), zip.clone(), "ci_archive", "CI Run"),
        (
            "/upload/allure-results".into(),
            in_project(&one),
            "uploaded_file",
            "Imported Run",
        ),
        (
            "/upload/allure-results-multiple".into(),
            in_project(&two),
            "uploaded_batch",
            "Imported Run",
        ),
        (
            "/upload/ci/allure-results".into(),
            in_project(&zip),
            "ci_archive",
            "CI Run",
        ),
    ] {
        let (status, reply) = shop.send(&path, admin, &body).await;
        assert_eq!(status, StatusCode::OK, "{path} {reply}");
        let import = &reply["data"];
        let results = if kind == "uploaded_batch" { 2 } else { 1 };
        assert_eq!(import["message"], "Test results imported successfully");
        assert_eq!(
            import["job"],
            json!({
                "merged": false, "sourceKind": kind, "status": "completed",
                "importedResults": results, "warningCount": 0, "warnings": []
            })
        );
        let run = &import["testRun"];
        assert_eq!(run["name"], format!("{name} [main] [c0ffee]"), "{path}");
        assert_eq!(
            (&run["status"], &run["branch"]),
            (&json!("completed"), &json!("main"))
        );
        assert_eq!(
            (&run["environment"], &run["tags"]),
            (&json!("stage"), &json!(["a", "b"]))
        );
        assert_eq!(run["stats"]["passed"], results);
        assert_eq!(*run, shop.get(&format!("/{}", id_of(import))).await);
    }
    assert_eq!(shop.count("running_import").await, 0);

    // The project of an old path: the field, for an archive also `project`, the
    // query, and then the default one.
    let project_of = async |path: &str, body: &Upload| {
        let (status, reply) = shop.send(path, admin, body).await;
        assert_eq!(status, StatusCode::OK, "{path} {reply}");
        reply["data"]["testRun"]["projectId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let query = format!("?projectId={}", shop.project);
    let named = |upload: &Upload| upload.clone().text("project", &shop.project);
    let (file, ci) = ("/upload/allure-results", "/upload/ci/allure-results");
    assert_eq!(
        project_of(&format!("{file}{query}"), &one).await,
        shop.project
    );
    assert_eq!(project_of(ci, &named(&zip)).await, shop.project);
    assert_eq!(project_of(file, &named(&one)).await, "default");
    let other = zip.clone().text("projectId", "default");
    assert_eq!(project_of(&format!("{ci}{query}"), &other).await, "default");

    let plain = upload()
        .text("runName", " Nightly ")
        .text("tags", "x, y,")
        .file("a-result.json", test("A"));
    let run = &shop.import(&plain).await["testRun"];
    assert_eq!(
        (&run["name"], &run["tags"]),
        (&json!("Nightly"), &json!(["x", "y"]))
    );
    assert_eq!(
        (&run["branch"], &run["environment"]),
        (&Value::Null, &Value::Null)
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_report_is_stored_with_its_steps_and_files() {
    let offline = [
        ("MINIO_ENDPOINT", "127.0.0.1"),
        ("MINIO_PORT", "1"),
        ("MINIO_ACCESS_KEY", "synthetic"),
        ("MINIO_SECRET_KEY", "synthetic"),
    ];
    // Without the object storage, large files stay in the database too.
    let shop = Shop::open(&offline).await;
    let screen: Vec<u8> = (0..300_000_u32).map(|n| (n % 251) as u8).collect();
    let file = |name: &str, source: &str, kind: &str| json!({"name": name, "source": source, "type": kind});
    let result = json!({
        "uuid": Uuid::new_v4().to_string(), "historyId": "h1", "name": "Pay", "status": "FAILED",
        "start": 1_767_322_000_000_i64, "stop": 1_767_322_001_500_i64,
        "statusDetails": {"message": "no money"},
        "labels": [
            {"name": "suite", "value": "Cart"}, {"name": "testCaseId", "value": "17"},
            {"name": "veriqorn.testCaseId.status", "value": "claimed"}
        ],
        "parameters": [{"name": "browser", "value": "x"}],
        "attachments": [file("log", "log.txt", "text/plain"), file("lost", "lost.png", "image/png")],
        "steps": [
            {"name": "Open", "status": "passed", "start": 1_767_322_000_000_i64, "stop": 1_767_322_000_100_i64},
            {"name": "Submit", "status": "failed", "statusDetails": {"message": "no money", "trace": "at x"},
             "start": 1_767_322_000_100_i64, "stop": 1_767_322_001_500_i64,
             "attachments": [file("screen", "screen.png", "image/png")],
             "steps": [{"name": "Click", "status": "broken", "attachments": [file("again", "screen.png", "image/png")]}]}
        ]
    });
    let form = upload()
        .file("a-result.json", result.to_string())
        .file(
            "b-result.json",
            json!({"name": "Odd", "status": "unknown"}).to_string(),
        )
        .file("c-result.json", "{broken")
        .file("d-container.json", "{}")
        .file("log.txt", "hello")
        .file("screen.png", &screen);
    let import = shop.import(&form).await;
    let (id, job) = (id_of(&import), &import["job"]);
    assert_eq!(
        (&job["importedResults"], &job["warningCount"]),
        (&json!(2), &json!(3))
    );
    let warnings: Vec<_> = job["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        warnings,
        [
            "a result has an unknown status and is stored as broken",
            "a result names a file that the report does not have",
            "the file is not valid JSON, or has too many levels",
        ]
    );
    assert_eq!(import["testRun"]["stats"]["failed"], 1);
    assert_eq!(import["testRun"]["stats"]["broken"], 1);

    let results = shop.get(&format!("/{id}/results")).await;
    let pay = item(&results["items"], "Pay");
    assert_eq!(pay["duration"], 1500);
    assert_eq!(pay["parameters"], result["parameters"]);
    let labels = pay["labels"].as_array().unwrap().iter();
    let status = labels.filter(|label| label["name"] == "veriqorn.testCaseId.status");
    assert_eq!(status.count(), 1);
    let submit = &pay["steps"][1];
    assert_eq!(
        (&pay["steps"][0]["name"], &submit["name"]),
        (&json!("Open"), &json!("Submit"))
    );
    assert_eq!(submit["statusDetails"]["trace"], "at x");
    let click = &submit["childSteps"][0];
    assert_eq!(click["name"], "Click");

    let log = item(&pay["attachments"], "log");
    assert_eq!(shop.content(id, log).await.unwrap(), b"hello");
    assert!(
        shop.content(id, item(&pay["attachments"], "lost"))
            .await
            .is_none()
    );
    for (step, name) in [(submit, "screen"), (click, "again")] {
        let file = item(&step["attachments"], name);
        assert_eq!(shop.content(id, file).await.unwrap(), screen, "{name}");
    }

    // Steps without a time stay in the order of the report.
    let names: Vec<String> = (0..150).map(|n| format!("step {n}")).collect();
    let children: Vec<Value> = names.iter().map(|name| json!({"name": name})).collect();
    let mut steps = children.clone();
    steps[70]["steps"] = json!(children);
    let many = json!({"name": "Many", "status": "passed", "steps": steps}).to_string();
    let import = shop.import(&upload().file("a-result.json", many)).await;
    let results = shop.get(&format!("/{}/results", id_of(&import))).await;
    let steps = &results["items"][0]["steps"];
    for steps in [steps, &steps[70]["childSteps"]] {
        let steps = steps.as_array().unwrap().iter();
        let found: Vec<_> = steps.map(|step| step["name"].as_str().unwrap()).collect();
        assert_eq!(found, names);
    }

    // Another test with the same number.
    let other = json!({"name": "Refund", "status": "passed", "testCaseId": "17"});
    let import = shop
        .import(&upload().file("a-result.json", other.to_string()))
        .await;
    let results = shop.get(&format!("/{}/results", id_of(&import))).await;
    let labels = &results["items"][0]["labels"];
    assert_eq!(
        item(labels, "veriqorn.testCaseId.status")["value"],
        "conflict"
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn only_maintainers_import() {
    let shop = Shop::open(&[]).await;
    let (_, viewer) = shop.member("viewer@example.test", "viewer").await;
    let (_, maintainer) = shop.member("maintainer@example.test", "maintainer").await;
    let (_, outsider) = shop.server.user(&shop.admin, "outsider@example.test").await;
    let key = async |token: &str| {
        let new = json!({"name": "CI"});
        let keys = "/api/v1/me/api-keys";
        shop.server.data("POST", keys, token, new).await
    };
    let (of_viewer, of_maintainer) = (key(&viewer).await, key(&maintainer).await);
    let secret = |key: &Value| {
        key["key"]
            .as_str()
            .unwrap_or_else(|| panic!("{key}"))
            .to_owned()
    };

    // Nobody reads the body of a request that is refused: it never ends.
    let of_project = |name: &str| shop.jobs.replace("allure-jobs", name);
    for (token, expected) in [
        (String::new(), "401 AUTH_REQUIRED"),
        ("vq_unknown".into(), "401 AUTH_INVALID"),
        (viewer.clone(), "403 PROJECT_FORBIDDEN"),
        (outsider.clone(), "403 PROJECT_FORBIDDEN"),
        (secret(&of_viewer), "403 PROJECT_FORBIDDEN"),
    ] {
        for name in [
            "allure-jobs",
            "allure/files",
            "allure/batch-files",
            "allure/ci-zip",
            "allure/path",
        ] {
            let path = of_project(name);
            let sent = shop.server.post(&path, &token, FORM, endless());
            let refused = refusal(timeout(WAIT, sent).await.expect("the body is read"));
            assert_eq!(refused, expected, "{name}");
        }
        for path in FORM_PATHS {
            let form = upload()
                .text("projectId", &shop.project)
                .file("a-result.json", test("A"));
            assert_eq!(shop.refused(path, &token, &form).await, expected, "{path}");
        }
        for path in ["/upload/allure-results-from-path", "/allure-import/import"] {
            let body = json!({"projectId": shop.project, "directoryPath": "x"});
            assert_eq!(
                shop.server.refusal("POST", path, &token, body).await,
                expected,
                "{path}"
            );
        }
    }
    for path in ["/upload/allure-results", "/allure-import/import"] {
        let refused = timeout(WAIT, shop.server.post(path, "", FORM, endless())).await;
        assert_eq!(
            refusal(refused.expect("the body is read")),
            "401 AUTH_REQUIRED"
        );
    }
    assert_eq!(shop.count("test_run").await, 0);

    let form = upload().file("a-result.json", test("A"));
    let ci = secret(&of_maintainer);
    assert_eq!(shop.send(&shop.jobs, &ci, &form).await.0, StatusCode::OK);
    let path = format!("/api/v1/me/api-keys/{}", of_maintainer["id"]);
    let path = path.replace('"', "");
    shop.server
        .call("DELETE", &path, &maintainer, Value::Null)
        .await;
    assert_eq!(
        shop.refused(&shop.jobs, &ci, &form).await,
        "401 AUTH_INVALID"
    );
    let expired = secret(&key(&maintainer).await);
    let expire = r#"UPDATE public.api_key SET "expiresAt" = now() - interval '1 day'"#;
    shop.db().await.execute(expire, &[]).await.unwrap();
    assert_eq!(
        shop.refused(&shop.jobs, &expired, &form).await,
        "401 AUTH_INVALID"
    );

    let archive = r#"UPDATE public.project SET "isArchived" = true WHERE id = $1"#;
    shop.db()
        .await
        .execute(archive, &[&shop.project])
        .await
        .unwrap();
    assert_eq!(
        shop.refused(&shop.jobs, &maintainer, &form).await,
        "400 PROJECT_ARCHIVED"
    );
    assert_eq!(shop.count("test_run").await, 1);
}

/// The results of more than one part. This one has the number that waits for
/// [`LOCK_NUMBERS`].
fn results(numbered: &str) -> Vec<(String, String)> {
    let names = (0..=100).map(|n| format!("t{n:03}"));
    let result = |name: String| {
        let mut result = json!({"name": name, "status": "passed"});
        if name == numbered {
            result["testCaseId"] = json!("9");
        }
        (format!("{name}-result.json"), result.to_string())
    };
    names.map(result).collect()
}

/// More than one part. The first one waits for [`LOCK_NUMBERS`].
fn two_parts() -> Upload {
    let results = results("t000").into_iter();
    results.fold(upload(), |form, (name, result)| form.file(&name, result))
}

impl Shop {
    /// Starts an import of [`two_parts`] and stops it in the second one, as it
    /// goes when a server is killed.
    async fn crash(&self, target: Target) {
        let last = match target {
            // The parts of a replacement are in the order of the checksums.
            Target::Replace(_) => (0..=100)
                .map(|n| format!("t{n:03}"))
                .max_by_key(|name| super::allure::checksum(name))
                .unwrap(),
            _ => "t100".to_owned(),
        };
        self.crash_with(target, results(&last)).await;
    }

    /// [`Self::crash`] with these results. One of them has the number that waits.
    async fn crash_with(&self, target: Target, results: Vec<(String, String)>) {
        let files: Vec<File<'_>> = results
            .iter()
            .map(|(name, result)| File::new(name, result.as_bytes()))
            .collect();
        let report = Report::archive(&Slice::of(&write::archive(&files))).unwrap();
        let admin = r#"SELECT id FROM public."user" WHERE role = 'admin'"#;
        let id: i32 = self.db().await.query_one(admin, &[]).await.unwrap().get(0);
        let user = json!({"sub": id.to_string(), "email": "", "name": "", "role": "admin"});
        let user = CurrentUser::from_account(&user).unwrap();
        let mut db = self.db().await;
        let open = db.transaction().await.unwrap();
        open.batch_execute(LOCK_NUMBERS).await.unwrap();
        let (state, project) = (self.server.state.clone(), self.project.clone());
        let import = tokio::spawn(async move {
            let import = pipeline::run(&state, &user, &project, target, report);
            import.await.map(|_| ())
        });
        self.server.database.wait_for_blocked(1).await;
        import.abort();
        assert!(import.await.unwrap_err().is_cancelled());
        open.rollback().await.unwrap();
    }

    /// What the server does some minutes later.
    async fn later(&self) {
        let age = r#"UPDATE public.running_import SET "seenAt" = "seenAt" - interval '3 minutes'"#;
        self.db().await.execute(age, &[]).await.unwrap();
        sweep(&self.server.state).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_import_ends_when_its_user_or_its_run_is_gone() {
    let shop = Shop::open(&[]).await;
    let (id, maintainer) = shop.member("maintainer@example.test", "maintainer").await;
    shop.claim_number("9").await;
    let withdraw = format!(r#"DELETE FROM public.project_membership WHERE "userId" = {id}"#);
    for (change, expected, status) in [
        (
            // What `sweep` does.
            r#"WITH mark AS (DELETE FROM public.running_import RETURNING "runId")
               UPDATE public.test_run SET status = 'failed', "endTime" = now()
               WHERE id IN (SELECT "runId" FROM mark)"#,
            "409 IMPORT_INTERRUPTED",
            Some("failed"),
        ),
        (
            "DELETE FROM public.test_run WHERE status = 'running'",
            "409 IMPORT_INTERRUPTED",
            None,
        ),
        (&withdraw, "403 PROJECT_FORBIDDEN", Some("failed")),
    ] {
        let mut events = shop.server.state.events.subscribe();
        let mut db = shop.db().await;
        let open = db.transaction().await.unwrap();
        open.batch_execute(LOCK_NUMBERS).await.unwrap();
        let form = two_parts();
        let import = shop.refused(&shop.jobs, &maintainer, &form);
        let change = async {
            // The import waits for this lock, and the change for the import.
            shop.server.database.wait_for_blocked(1).await;
            let db = shop.db().await;
            let unlock = async {
                shop.server.database.wait_for_blocked(2).await;
                open.rollback().await.unwrap();
            };
            tokio::join!(db.batch_execute(change), unlock).0.unwrap();
        };
        let (refused, ()) = tokio::join!(import, change);
        assert_eq!(refused, expected);
        let (kind, run) = next(&mut events).await;
        assert_eq!(kind, RunEventKind::Started);
        if expected.starts_with("403") {
            assert_eq!(next(&mut events).await, (RunEventKind::Finished, run));
        }
        if let Some(status) = status {
            assert_eq!(shop.get(&format!("/{run}")).await["status"], status);
            // The results of the first part stay, as they show what was there.
            assert_eq!(shop.names(run).await.len(), 100);
        }
        assert!(events.try_recv().is_err());
        assert_eq!(shop.count("running_import").await, 0);
    }
    assert_eq!(shop.count("test_run").await, 2);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_import_goes_on_without_its_client() {
    let shop = Shop::open(&[]).await;
    shop.claim_number("9").await;
    let mut events = shop.server.state.events.subscribe();
    let mut db = shop.db().await;
    let open = db.transaction().await.unwrap();
    open.batch_execute(LOCK_NUMBERS).await.unwrap();
    let form = two_parts();
    tokio::select! {
        _ = shop.import(&form) => panic!("the import has not waited"),
        () = shop.server.database.wait_for_blocked(1) => {}
    }
    open.rollback().await.unwrap();
    let (kind, run) = next(&mut events).await;
    assert_eq!(kind, RunEventKind::Started);
    assert_eq!(next(&mut events).await, (RunEventKind::NewResults, run));
    assert_eq!(next(&mut events).await, (RunEventKind::Finished, run));
    assert_eq!(shop.get(&format!("/{run}")).await["status"], "completed");
    assert_eq!(shop.names(run).await.len(), 101);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_failure_leaves_no_half_of_an_addition() {
    let shop = Shop::open(&[]).await;
    let refuse = "ALTER TABLE public.test_result ADD CHECK (name <> 't100')";
    shop.db().await.batch_execute(refuse).await.unwrap();
    let mut events = shop.server.state.events.subscribe();
    let form = two_parts();
    let refused = shop.refused(&shop.jobs, &shop.admin, &form).await;
    assert_eq!(refused, "500 INTERNAL_ERROR");
    let (_, failed) = next(&mut events).await;
    assert_eq!(next(&mut events).await, (RunEventKind::Finished, failed));
    let run = shop.get(&format!("/{failed}")).await;
    assert_eq!(run["status"], "failed");
    assert!(run["endTime"].is_string());

    let id = shop.run("Nightly").await;
    let form = form.text("testRunId", &id.to_string());
    let refused = shop.refused(&shop.jobs, &shop.admin, &form).await;
    assert_eq!(refused, "500 INTERNAL_ERROR");
    assert!(shop.names(id).await.is_empty());
    assert_eq!(shop.get(&format!("/{id}")).await["status"], "running");
    assert_eq!(shop.count("running_import").await, 0);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_import_of_a_stopped_server_fails_its_run() {
    let shop = Shop::open(&[]).await;
    let mut runs = Vec::new();
    for (name, age) in [("Old", 3), ("Young", 1), ("Locked", 9), ("Other", 5)] {
        let id = shop.run(name).await as i32;
        let mark = r#"
            INSERT INTO public.running_import
            VALUES ($1, now() AT TIME ZONE 'UTC' - make_interval(mins => $2))
        "#;
        shop.db().await.execute(mark, &[&id, &age]).await.unwrap();
        runs.push(id);
    }
    // No import, but a run that a client fills by itself.
    runs.push(shop.run("By hand").await as i32);
    let mut events = shop.server.state.events.subscribe();
    let mut db = shop.db().await;
    let open = db.transaction().await.unwrap();
    let lock = "SELECT 1 FROM public.test_run WHERE id = $1 FOR UPDATE";
    open.execute(lock, &[&runs[2]]).await.unwrap();
    sweep(&shop.server.state).await.unwrap();
    open.rollback().await.unwrap();
    for id in [runs[0], runs[3]] {
        assert_eq!(next(&mut events).await, (RunEventKind::Finished, id.into()));
    }
    assert!(events.try_recv().is_err());
    let mut statuses = Vec::new();
    for id in &runs {
        let run = shop.get(&format!("/{id}")).await;
        statuses.push(run["status"].as_str().unwrap().to_owned());
    }
    assert_eq!(
        statuses,
        ["failed", "running", "running", "failed", "running"]
    );
    assert_eq!(shop.count("running_import").await, 2);

    // The commit of an import has worked, but its answer was lost.
    let import = shop
        .import(&upload().file("a-result.json", test("A")))
        .await;
    let id = id_of(&import);
    let mark = Mark::new(id as i32, Kind::New, &super::identity::Tests::default());
    give_up(&shop.server.state, &shop.project, &mark)
        .await
        .unwrap();
    assert_eq!(shop.get(&format!("/{id}")).await["status"], "completed");
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_addition_leaves_another_import_of_its_run_alone() {
    let shop = Shop::open(&[]).await;
    let mut events = shop.server.state.events.subscribe();
    let large = (0..600).fold(upload(), |form, n| {
        form.file(&format!("{n:03}-result.json"), test(&format!("t{n:03}")))
    });
    let addition = async {
        let (kind, run) = next(&mut events).await;
        assert_eq!(kind, RunEventKind::Started);
        let form = upload().text("testRunId", &run.to_string());
        shop.import(&form.file("a-result.json", test("A"))).await;
        run
    };
    let (import, run) = tokio::join!(shop.import(&large), addition);
    assert_eq!(id_of(&import), run);
    assert_eq!(shop.names(run).await.len(), 601);
    assert_eq!(shop.get(&format!("/{run}")).await["status"], "completed");
    assert_eq!(shop.count("running_import").await, 0);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_interrupted_addition_is_undone_and_fails_the_run() {
    let shop = Shop::open(&[]).await;
    shop.claim_number("9").await;
    let old = upload().file("a-result.json", test("Old"));
    let id = id_of(&shop.import(&old).await);
    let run = async || shop.get(&format!("/{id}")).await;
    let end = run().await["endTime"].clone();
    let to_run = |form: Upload| form.text("testRunId", &id.to_string());
    shop.crash(Target::Add(id as i32)).await;
    assert_eq!(shop.names(id).await.len(), 101);

    let mut events = shop.server.state.events.subscribe();
    shop.later().await;
    assert_eq!(shop.names(id).await, ["Old"]);
    for kind in [RunEventKind::Updated, RunEventKind::Finished] {
        assert_eq!(next(&mut events).await, (kind, id));
    }
    let failed = run().await;
    assert_eq!(
        (&failed["status"], &failed["endTime"]),
        (&json!("failed"), &end)
    );
    shop.later().await;
    assert!(events.try_recv().is_err());

    // Only the same report makes good for it.
    let other = to_run(upload().file("a-result.json", test("Other")));
    let import = shop.import(&other).await;
    assert_eq!(import["testRun"]["status"], "failed");
    assert_eq!(
        import["job"]["warnings"],
        json!([{"count": 1, "message":
            "another import into this run was interrupted, so the run is failed until that is repeated"}])
    );
    let import = shop.import(&to_run(two_parts())).await;
    assert_eq!(import["testRun"]["status"], "completed");
    assert_eq!(import["job"]["warningCount"], 0);
    assert_eq!(shop.names(id).await.len(), 103);
    assert_eq!(shop.count("running_import").await, 0);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_interrupted_replacement_fails_the_run() {
    let shop = Shop::open(&[]).await;
    shop.claim_number("9").await;
    let first = shop.import(&two_parts()).await["testRun"].take();
    let id = first["id"].as_i64().unwrap();
    let run = async || shop.get(&format!("/{id}")).await;
    let again = two_parts().text("parentRunId", &id.to_string());
    let crash = async || {
        shop.crash(Target::Replace(id as i32)).await;
        shop.later().await;
        let failed = run().await;
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["endTime"], first["endTime"]);
    };
    // Twice, and one repetition makes good for one of them.
    crash().await;
    crash().await;
    assert_eq!(shop.import(&again).await["testRun"]["status"], "failed");
    let import = shop.import(&again).await;
    assert_eq!(import["testRun"], first);
    assert_eq!(shop.names(id).await.len(), 101);
    assert_eq!(shop.count("running_import").await, 0);

    // The run of a client that has not ended it yet.
    let open = shop.run("Open").await;
    shop.crash(Target::Replace(open as i32)).await;
    shop.later().await;
    assert_eq!(shop.get(&format!("/{open}")).await["status"], "failed");
    let form = two_parts().text("parentRunId", &open.to_string());
    let import = shop.import(&form).await;
    assert_eq!(import["testRun"]["status"], "running");
    assert_eq!(import["testRun"]["endTime"], Value::Null);

    // A maintainer can say that the run is good as it is.
    crash().await;
    let path = format!("/api/v1/projects/{}/runs/{id}/complete", shop.project);
    let ended = shop.server.data("POST", &path, &shop.admin, json!({}));
    assert_eq!(ended.await["status"], "completed");
    shop.later().await;
    assert_eq!(run().await["status"], "completed");
    assert_eq!(shop.count("running_import").await, 0);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_interrupted_import_can_be_repeated_at_once() {
    let shop = Shop::open(&[]).await;
    shop.claim_number("9").await;
    let id = shop.run("Nightly").await;
    for (field, target) in [
        ("testRunId", Target::Add(id as i32)),
        ("parentRunId", Target::Replace(id as i32)),
    ] {
        shop.crash(target).await;
        // Nobody knows yet that the first one has stopped.
        let form = two_parts().text(field, &id.to_string());
        let import = shop.import(&form).await;
        assert_eq!(import["testRun"]["status"], "completed", "{field}");
        shop.later().await;
        assert_eq!(shop.names(id).await.len(), 101, "{field}");
        let run = shop.get(&format!("/{id}")).await;
        assert_eq!(run["status"], "completed", "{field}");
        assert_eq!(shop.count("running_import").await, 0);
    }
}

/// A result of the test `flaky` with these parameters, given as name and value.
fn flaky(file: &str, parameters: &[(&str, &str)]) -> (String, String) {
    let parameters: Vec<_> = parameters
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    let result = json!({
        "name": "flaky", "status": "passed", "parameters": parameters,
        "labels": [{"name": "suite", "value": "Shop"}],
    });
    (format!("{file}-result.json"), result.to_string())
}

/// What a client sends again is seldom the same: a flaky test runs once more or
/// once less, and some parameters are always new. But a report that lacks a test
/// does not make good for the first one.
#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_repeated_import_is_known_by_its_tests() {
    const NEW: &[&str] = &[
        "2026-01-02T03:04:05.678Z",
        "2026-01-02T03:09:41.002Z",
        "2026-01-02T03:09:42.117Z",
    ];
    type Runs<'a> = &'a [&'a [(&'a str, &'a str)]];
    let cases: &[(&str, Runs<'_>, Runs<'_>, bool)] = &[
        ("one more retry", &[&[]], &[&[], &[]], true),
        ("one retry less", &[&[], &[]], &[&[]], true),
        (
            "a time that is always new",
            &[&[("started", NEW[0])]],
            &[&[("started", NEW[1])]],
            true,
        ),
        (
            "both",
            &[&[("browser", "firefox"), ("started", NEW[0])]],
            &[
                &[("browser", "firefox"), ("started", NEW[1])],
                &[("browser", "firefox"), ("started", NEW[2])],
            ],
            true,
        ),
        (
            "a small number that is always new",
            &[&[("seed", "7")]],
            &[&[("seed", "12")]],
            true,
        ),
        ("the test is missing", &[&[]], &[], false),
        (
            "a case of the test is missing",
            &[&[("user", "guest")], &[("user", "admin")]],
            &[&[("user", "guest")]],
            false,
        ),
        (
            "a case with a new time is missing",
            &[
                &[("user", "guest"), ("started", NEW[0])],
                &[("user", "admin"), ("started", NEW[0])],
            ],
            &[&[("user", "guest"), ("started", NEW[1])]],
            false,
        ),
        (
            "a date is a case here",
            &[&[("date", "2026-01-01")], &[("date", "2026-02-01")]],
            &[&[("date", "2026-01-01")]],
            false,
        ),
        (
            "another browser",
            &[&[("browser", "chromium")]],
            &[&[("browser", "firefox")]],
            false,
        ),
        (
            "another version of the runtime",
            &[&[("node", "18")]],
            &[&[("node", "20")]],
            false,
        ),
    ];
    let shop = Shop::open(&[]).await;
    shop.claim_number("9").await;
    for (field, replaces) in [("testRunId", false), ("parentRunId", true)] {
        for (case, first, second, is_repeat) in cases {
            let report = |runs: Runs<'_>| {
                let last = if replaces {
                    let names = (0..=100).map(|n| format!("t{n:03}"));
                    let last = names.max_by_key(|name| super::allure::checksum(name));
                    last.unwrap()
                } else {
                    "t100".to_owned()
                };
                let runs = runs.iter().enumerate();
                let mut report: Vec<_> = runs
                    .map(|(n, parameters)| flaky(&format!("flaky-{n}"), parameters))
                    .collect();
                report.extend(results(&last));
                report
            };
            // The old results of both kinds are there, as after a run with all of
            // them. Without any, a replacement replaces less.
            let old = [report(first), report(second)].concat().into_iter();
            let old = old.enumerate().fold(upload(), |form, (n, (name, result))| {
                form.file(&format!("{n}-{name}"), result)
            });
            let id = id_of(&shop.import(&old).await);
            let target = if replaces {
                Target::Replace(id as i32)
            } else {
                Target::Add(id as i32)
            };
            shop.crash_with(target, report(first)).await;
            shop.later().await;
            let status = shop.get(&format!("/{id}")).await["status"].clone();
            assert_eq!(status, "failed", "{field}: {case}");
            let again = report(second).into_iter();
            let again = again.fold(upload(), |form, (name, result)| form.file(&name, result));
            let import = shop.import(&again.text(field, &id.to_string())).await;
            let expected = if *is_repeat { "completed" } else { "failed" };
            assert_eq!(import["testRun"]["status"], expected, "{field}: {case}");
        }
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_replacement_that_fails_halfway_fails_the_run() {
    let shop = Shop::open(&[]).await;
    let id = id_of(&shop.import(&two_parts()).await);
    let last = (0..=100).map(|n| format!("t{n:03}"));
    let last = last.max_by_key(|name| super::allure::checksum(name));
    for (refused, status) in [("t", "completed"), (&last.unwrap(), "failed")] {
        let check = format!(
            "ALTER TABLE public.test_result ADD CONSTRAINT halfway CHECK (name NOT LIKE '{refused}%') NOT VALID"
        );
        shop.db().await.batch_execute(&check).await.unwrap();
        let form = two_parts().text("parentRunId", &id.to_string());
        let answer = shop.refused(&shop.jobs, &shop.admin, &form).await;
        assert_eq!(answer, "500 INTERNAL_ERROR");
        // Without a new result, nothing has changed.
        let run = shop.get(&format!("/{id}")).await;
        assert_eq!(run["status"], status, "{refused}");
        let drop = "ALTER TABLE public.test_result DROP CONSTRAINT halfway";
        shop.db().await.batch_execute(drop).await.unwrap();
    }
    let form = two_parts().text("parentRunId", &id.to_string());
    let import = shop.import(&form).await;
    assert_eq!(import["testRun"]["status"], "completed");
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_file_for_the_database_has_its_place_in_the_memory() {
    let offline = [
        ("MINIO_ENDPOINT", "127.0.0.1"),
        ("MINIO_PORT", "1"),
        ("MINIO_ACCESS_KEY", "synthetic"),
        ("MINIO_SECRET_KEY", "synthetic"),
    ];
    let shop = Shop::open(&offline).await;
    shop.claim_number("9").await;
    let memory = &shop.server.state.imports.memory;
    let all = memory.available_permits();
    let screen = format!("{}-attachment.bin", Uuid::new_v4());
    let result = json!({"name": "A", "status": "passed", "testCaseId": "9", "attachments": [
        {"name": "screen", "source": screen, "type": "application/octet-stream"},
    ]});
    let mut db = shop.db().await;
    let open = db.transaction().await.unwrap();
    open.batch_execute(LOCK_NUMBERS).await.unwrap();
    let form = upload().file("a-result.json", result.to_string());
    let form = form.file(&screen, vec![7; 5 << 20]);
    let look = async {
        shop.server.database.wait_for_blocked(1).await;
        // The file, and its copies in the driver of the database.
        assert_eq!(all - memory.available_permits(), 16);
        open.rollback().await.unwrap();
    };
    let (import, ()) = tokio::join!(shop.import(&form), look);
    assert_eq!(memory.available_permits(), all);
    let results = shop.get(&format!("/{}/results", id_of(&import))).await;
    let file = &results["items"][0]["attachments"][0];
    let content = shop.content(id_of(&import), file).await.unwrap();
    assert_eq!(content.len(), 5 << 20);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn files_with_the_same_name_are_not_lost_silently() {
    let shop = Shop::open(&[]).await;
    let form = upload()
        .file("a-result.json", test("A"))
        .file("a-result.json", test("B"))
        .file("a-result.json", test("C"));
    let zip = write::archive(&[
        File::new("results/a-result.json", test("A").as_bytes()),
        File::new("results\\a-result.json", test("B").as_bytes()),
        File::new("./results/a-result.json", test("C").as_bytes()),
        File::new("other/a.txt", b"1"),
        File::new("other/a.txt", b"2"),
    ]);
    for form in [form, upload().file("results.zip", zip)] {
        let import = shop.import(&form).await;
        assert_eq!(shop.names(id_of(&import)).await, ["C"]);
        assert_eq!(
            import["job"]["warnings"],
            json!([{"count": 2, "message":
                "another file of the report has the same name, and only the last one is imported"}])
        );
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn results_are_added_to_a_run_or_replaced() {
    let shop = Shop::open(&[]).await;
    let of = |suite: &str, name: &str, status: &str| {
        let labels = json!([{"name": "suite", "value": suite}]);
        json!({"name": name, "status": status, "labels": labels}).to_string()
    };
    let screen = format!("{}-attachment.txt", Uuid::new_v4());
    let named = |status: &str| {
        json!({"name": "Files", "status": status, "attachments": [
            {"name": "late", "source": screen, "type": "text/plain"},
            {"name": "note", "source": "note.txt", "type": "text/plain"},
        ]})
        .to_string()
    };

    // A client makes a run and sends the report in two uploads.
    let id = shop.run("Nightly").await;
    let mut events = shop.server.state.events.subscribe();
    let to_run = upload().text("testRunId", &id.to_string());
    let first = to_run
        .clone()
        .file("a-result.json", of("Cart", "Add", "failed"));
    let first = first.file("b-result.json", named("passed"));
    let import = shop.import(&first).await;
    assert_eq!(
        (id_of(&import), &import["job"]["merged"]),
        (id, &json!(false))
    );
    assert_eq!(import["testRun"]["status"], "completed");
    for kind in [
        RunEventKind::NewResults,
        RunEventKind::Updated,
        RunEventKind::Finished,
    ] {
        assert_eq!(next(&mut events).await, (kind, id));
    }
    let second = to_run.file("c-result.json", of("Search", "Add", "passed"));
    let second = second
        .file(&screen, "late text")
        .file("note.txt", "of another test");
    shop.import(&second).await;
    assert_eq!(shop.names(id).await, ["Add", "Add", "Files"]);
    let files = async || {
        let results = shop.get(&format!("/{id}/results")).await;
        let files = item(&results["items"], "Files")["attachments"].clone();
        let late = shop.content(id, item(&files, "late")).await;
        (late, shop.content(id, item(&files, "note")).await)
    };
    // The name of the note is not unique, so it may be a different one.
    assert_eq!(files().await, (Some(b"late text".to_vec()), None));
    // What is there does not change.
    let to_run = upload().text("testRunId", &id.to_string());
    let third = to_run.file("d-result.json", of("Help", "Read", "passed"));
    shop.import(&third.file(&screen, "forged")).await;
    assert_eq!(files().await.0.unwrap(), b"late text");

    // A repeated test takes the place of the old one, and only of that.
    let mut events = shop.server.state.events.subscribe();
    let merge = upload()
        .text("parentRunId", &id.to_string())
        .text("testRunId", "1");
    let retry = merge.file("x-result.json", of("Cart", "Add", "passed"));
    let retry = retry.file("y-result.json", of("Cart", "Add", "skipped"));
    let import = shop.import(&retry).await;
    assert_eq!(
        (id_of(&import), &import["job"]["merged"]),
        (id, &json!(true))
    );
    assert_eq!(import["message"], "Test results merged into existing run");
    for kind in [RunEventKind::NewResults, RunEventKind::Updated] {
        assert_eq!(next(&mut events).await, (kind, id));
    }
    assert!(events.try_recv().is_err());
    assert_eq!(shop.names(id).await, ["Add", "Add", "Add", "Files", "Read"]);
    let stats = &import["testRun"]["stats"];
    assert_eq!(
        (&stats["failed"], &stats["skipped"]),
        (&json!(0), &json!(1))
    );

    // The status of the run stays.
    let open = shop.run("Open").await;
    let merge = upload().text("parentRunId", &open.to_string());
    let import = shop.import(&merge.file("a-result.json", test("A"))).await;
    assert_eq!(import["testRun"]["status"], "running");

    // Runs of other projects are not there.
    let form = upload().file("a-result.json", test("A"));
    let (status, reply) = shop
        .send("/upload/allure-results", &shop.admin, &form)
        .await;
    assert_eq!(status, StatusCode::OK);
    let foreign = id_of(&reply["data"]).to_string();
    for (field, value, expected) in [
        ("parentRunId", foreign.as_str(), "404 RUN_NOT_FOUND"),
        ("testRunId", &foreign, "404 RUN_NOT_FOUND"),
        ("testRunId", "99999", "404 RUN_NOT_FOUND"),
        ("testRunId", "1x", "400 RUN_VALIDATION"),
    ] {
        let form = form.clone().text(field, value);
        assert_eq!(
            shop.refused(&shop.jobs, &shop.admin, &form).await,
            expected,
            "{value}"
        );
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_bad_upload_leaves_no_run() {
    let shop = Shop::open(&[]).await;
    let result = || test("A");
    let good = |upload: Upload| upload.file("a-result.json", test("A"));
    let zip = |files: &[File<'_>]| upload().file("r.zip", write::archive(files));
    let (text, zeros) = (result(), vec![0; 20 << 20]);
    let and = |file: File<'_>| zip(&[File::new("a-result.json", text.as_bytes()), file]);
    let link = File {
        mode: 0o120_777,
        ..File::new("b-result.json", b"/etc/passwd")
    };
    let hidden = write::archive(&[link]);
    for (name, form, expected) in [
        ("empty", upload(), "400 IMPORT_VALIDATION"),
        (
            "no file",
            upload().text("runName", "x"),
            "400 IMPORT_VALIDATION",
        ),
        (
            "no result",
            upload().file("a.txt", "x"),
            "400 IMPORT_VALIDATION",
        ),
        (
            "broken result",
            upload().file("a-result.json", "{"),
            "400 IMPORT_VALIDATION",
        ),
        (
            "list",
            upload().file("a-result.json", "[1]"),
            "400 IMPORT_VALIDATION",
        ),
        (
            "not a zip",
            upload().file("a.zip", "PK but not a zip"),
            "400 IMPORT_ARCHIVE_INVALID",
        ),
        ("empty zip", zip(&[]), "400 IMPORT_VALIDATION"),
        (
            "only a link",
            upload().file("a.zip", hidden),
            "400 IMPORT_VALIDATION",
        ),
        (
            "slip",
            and(File::new("../../b-attachment.txt", b"x")),
            "400 IMPORT_ARCHIVE_INVALID",
        ),
        (
            "absolute",
            and(File::new("/tmp/b-attachment.txt", b"x")),
            "400 IMPORT_ARCHIVE_INVALID",
        ),
        (
            "windows",
            and(File::new("C:\\b.txt", b"x")),
            "400 IMPORT_ARCHIVE_INVALID",
        ),
        (
            "bomb",
            and(File::new("b-attachment.bin", &zeros)),
            "413 IMPORT_ARCHIVE_TOO_LARGE",
        ),
        (
            "kind",
            good(upload().text("sourceKind", "x")),
            "400 IMPORT_VALIDATION",
        ),
        (
            "path",
            good(upload().text("sourceKind", "directory_path")),
            "400 IMPORT_VALIDATION",
        ),
        (
            "not one zip",
            good(upload().text("sourceKind", "ci_archive")),
            "400 IMPORT_VALIDATION",
        ),
        (
            "nul",
            good(upload().text("runName", "a\0")),
            "400 IMPORT_VALIDATION",
        ),
    ] {
        assert_eq!(
            shop.refused(&shop.jobs, &shop.admin, &form).await,
            expected,
            "{name}"
        );
    }
    let two = good(upload()).file("b-result.json", result());
    for (path, form) in [
        ("allure/files", &two),
        ("allure/files", &upload()),
        ("allure/batch-files", &upload()),
        ("allure/ci-zip", &two),
        ("allure/ci-zip", &good(upload())),
    ] {
        let path = shop.jobs.replace("allure-jobs", path);
        let refused = shop.refused(&path, &shop.admin, form).await;
        assert_eq!(refused, "400 IMPORT_VALIDATION", "{path}");
    }
    let cut = Body::from(good(upload()).0);
    for (content_type, body) in [
        (FORM, cut),
        (FORM, Body::empty()),
        ("multipart/form-data", good(upload()).body()),
    ] {
        let sent = shop
            .server
            .post(&shop.jobs, &shop.admin, content_type, body)
            .await;
        assert_eq!(refusal(sent), "400 IMPORT_VALIDATION");
    }

    // The archive says that the file is small. Only the file is lost.
    let named = json!({"name": "A", "status": "passed", "attachments": [{"source": "b.bin"}]});
    let named = named.to_string();
    let liar = File {
        size: Some(10),
        ..File::new("b.bin", &zeros)
    };
    let form = zip(&[File::new("a-result.json", named.as_bytes()), liar]);
    assert_eq!(shop.count("test_run").await, 0);
    let import = shop.import(&form).await;
    assert_eq!(import["job"]["warningCount"], 1);
    let stored = "SELECT count(*) FROM public.test_attachment WHERE content IS NULL";
    let stored: i64 = shop.db().await.query_one(stored, &[]).await.unwrap().get(0);
    assert_eq!(stored, 1);

    let hostile = json!({
        "name": "'; DROP TABLE test_run; --\u{0}", "uuid": "../../x", "status": ["passed"],
        "start": 1e300, "stop": -5, "labels": [{"name": {"a": 1}, "value": [[[]]]}, 5, null],
        "parameters": {"__proto__": "\u{0}"}, "testCaseId": "9".repeat(500),
        "steps": [{"name": "\u{0}", "start": "x", "attachments": [{"source": "../../etc/passwd"}]}, 1],
        "attachments": "x"
    });
    let form = upload().file("a-result.json", hostile.to_string());
    let import = shop.import(&form.file("b-result.json", &text)).await;
    assert_eq!(import["job"]["importedResults"], 2);
    shop.get(&format!("/{}/results", id_of(&import))).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_import_from_a_path_needs_a_named_directory() {
    let shop = Shop::open(&[]).await;
    let old = shop.jobs.replace("allure-jobs", "allure/path");
    let job = |path: &str| json!({"source": {"kind": "directory_path", "directoryPath": path}});
    let flat = |path: &str| json!({"directoryPath": path, "projectId": shop.project});
    let (admin, server) = (&shop.admin, &shop.server);
    for path in ["report", "/etc", "../..", "."] {
        for (route, body) in [
            (shop.jobs.as_str(), job(path)),
            (&old, flat(path)),
            ("/upload/allure-results-from-path", flat(path)),
            ("/allure-import/import", flat(path)),
        ] {
            let refused = server.refusal("POST", route, admin, body).await;
            assert_eq!(refused, "403 IMPORT_PATH_DISABLED", "{route} {path}");
        }
    }
    for (route, body, expected) in [
        (shop.jobs.as_str(), json!({}), "400 IMPORT_VALIDATION"),
        (&shop.jobs, json!([]), "400 IMPORT_VALIDATION"),
        (
            &shop.jobs,
            json!({"source": {"kind": "uploaded_file"}}),
            "400 IMPORT_VALIDATION",
        ),
        (
            &shop.jobs,
            json!({"source": {"kind": "directory_path"}}),
            "400 IMPORT_VALIDATION",
        ),
        (&old, json!({"directoryPath": 1}), "400 IMPORT_VALIDATION"),
        (
            "/allure-import/import",
            json!({"projectId": shop.project}),
            "400 IMPORT_VALIDATION",
        ),
        (
            "/allure-import/import",
            json!({"projectId": "none"}),
            "404 PROJECT_NOT_FOUND",
        ),
    ] {
        assert_eq!(server.refusal("POST", route, admin, body).await, expected);
    }
    assert_eq!(shop.count("test_run").await, 0);
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_directory_is_imported_and_nothing_outside_of_it() {
    use std::{fs, os::unix::fs::symlink};
    let base = std::env::temp_dir().join(format!("veriqorn-test-{}", Uuid::new_v4()));
    let root = base.join("reports");
    fs::create_dir_all(root.join("run")).unwrap();
    fs::create_dir(base.join("secret")).unwrap();
    let named = json!({"name": "A", "status": "passed", "attachments": [
        {"name": "log", "source": "log.txt"}, {"name": "link", "source": "link.txt"},
        {"name": "up", "source": "../../secret/token"},
    ]});
    fs::write(root.join("run/a-result.json"), named.to_string()).unwrap();
    fs::write(root.join("run/log.txt"), "hello").unwrap();
    fs::write(base.join("secret/token"), "secret").unwrap();
    fs::write(base.join("secret/a-result.json"), test("Secret")).unwrap();
    symlink(base.join("secret/token"), root.join("run/link.txt")).unwrap();
    symlink(base.join("secret"), root.join("linked")).unwrap();

    let shop = Shop::open(&[("ALLURE_IMPORT_ROOT", root.to_str().unwrap())]).await;
    let (admin, server) = (&shop.admin, &shop.server);
    let old = shop.jobs.replace("allure-jobs", "allure/path");
    let job = |path: &str| {
        json!({
            "run": {"branch": "main", "tags": ["a"], "runName": "Local"},
            "source": {"kind": "directory_path", "directoryPath": path}
        })
    };
    let flat = |path: &str| {
        json!({"directoryPath": path, "projectId": shop.project, "branch": "main", "tags": "a",
               "runName": "Local", "environment": null})
    };
    let absolute = root.join("run");
    for (route, body) in [
        (shop.jobs.as_str(), job("run")),
        (&shop.jobs, job(absolute.to_str().unwrap())),
        (&old, flat("./run/")),
        ("/upload/allure-results-from-path", flat("run")),
        ("/allure-import/import", flat("run")),
    ] {
        let import = server.data("POST", route, admin, body).await;
        assert_eq!(import["job"]["sourceKind"], "directory_path");
        assert_eq!(import["job"]["warningCount"], 2, "{route}");
        let run = &import["testRun"];
        assert_eq!(
            (&run["name"], &run["tags"]),
            (&json!("Local [main]"), &json!(["a"]))
        );
        let id = id_of(&import);
        let results = shop.get(&format!("/{id}/results")).await;
        let files = &results["items"][0]["attachments"];
        assert_eq!(
            shop.content(id, item(files, "log")).await.unwrap(),
            b"hello"
        );
        for name in ["link", "up"] {
            assert!(
                shop.content(id, item(files, name)).await.is_none(),
                "{name}"
            );
        }
    }
    let runs = shop.count("test_run").await;
    let secret = base.join("secret");
    for path in [
        "../secret",
        "run/../../secret",
        "linked",
        "/etc",
        secret.to_str().unwrap(),
        "none",
    ] {
        for (route, body) in [(shop.jobs.as_str(), job(path)), (&old, flat(path))] {
            let refused = server.refusal("POST", route, admin, body).await;
            let known = ["400 INVALID_PATH", "400 IMPORT_VALIDATION"];
            assert!(known.contains(&refused.as_str()), "{path}: {refused}");
        }
    }
    assert_eq!(shop.count("test_run").await, runs);
    fs::remove_dir_all(base).unwrap();
}

/// A body that never ends and never says anything.
fn endless() -> Body {
    Body::from_stream(futures_util::stream::pending::<
        Result<Vec<u8>, std::io::Error>,
    >())
}

/// The paths that name the project in the form, so after the start of the body.
const FORM_PATHS: [&str; 3] = [
    "/upload/allure-results",
    "/upload/allure-results-multiple",
    "/upload/ci/allure-results",
];

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_user_without_a_role_gets_no_slot() {
    let shop = Shop::open(&[]).await;
    let (_, viewer) = shop.member("viewer@example.test", "viewer").await;
    let (_, outsider) = shop.server.user(&shop.admin, "outsider@example.test").await;
    let refused = async |token: &str| {
        for path in FORM_PATHS {
            for query in [String::new(), format!("?projectId={}", shop.project)] {
                let path = format!("{path}{query}");
                let sent = shop.server.post(&path, token, FORM, endless());
                let sent = timeout(Duration::from_secs(5), sent).await;
                let refused = refusal(sent.unwrap_or_else(|_| panic!("{path} reads the body")));
                assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{path}");
            }
        }
    };
    refused(&viewer).await;
    refused(&outsider).await;

    // A role in a project that takes no imports is not enough either.
    let (_, former) = shop.member("former@example.test", "maintainer").await;
    let archive = r#"UPDATE public.project SET "isArchived" = true WHERE id = $1"#;
    let db = shop.db().await;
    db.execute(archive, &[&shop.project]).await.unwrap();
    let sent = shop.server.post(FORM_PATHS[0], &former, FORM, endless());
    let sent = timeout(Duration::from_secs(5), sent).await;
    let refused = refusal(sent.expect("the body is read"));
    assert_eq!(refused, "400 PROJECT_ARCHIVED");
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn one_user_leaves_slots_for_the_others() {
    let shop = Shop::open(&[]).await;
    let (_, slow) = shop.member("slow@example.test", "maintainer").await;
    let (_, other) = shop.member("other@example.test", "maintainer").await;
    let query = format!("?projectId={}", shop.project);
    let paths = [shop.jobs.clone(), format!("{}{query}", FORM_PATHS[0])];
    let uploads = (0..PARALLEL * 2).map(|n| {
        let path = &paths[n % paths.len()];
        shop.server.post(path, &slow, FORM, endless())
    });
    let import = async {
        sleep(Duration::from_millis(500)).await;
        let form = upload().file("a-result.json", test("A"));
        let (status, reply) = shop.send(&shop.jobs, &other, &form).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    };
    tokio::select! {
        () = import => {}
        _ = futures_util::future::join_all(uploads) => panic!("an endless upload has ended"),
        () = sleep(Duration::from_secs(10)) => panic!("one user holds every slot"),
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_import_waits_for_a_slot() {
    let shop = Shop::open(&[]).await;
    let slots = &shop.server.state.imports.slots;
    let mut taken = Vec::new();
    for user in 100.. {
        if taken.len() == PARALLEL {
            break;
        }
        taken.push(slots.take(user).await.unwrap());
    }
    let form = upload().file("a-result.json", test("A"));
    let free = async {
        sleep(Duration::from_millis(300)).await;
        assert_eq!(shop.count("test_run").await, 0);
        taken.pop();
    };
    tokio::join!(shop.import(&form), free);
    let _last = slots.take(1).await.unwrap();
    tokio::time::pause();
    let refused = slots.take(2).await.unwrap_err();
    assert_eq!(
        (refused.status.as_u16(), refused.code),
        (503, "IMPORT_BUSY")
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn files_go_to_the_object_storage_and_leave_with_their_result() {
    let url = std::env::var("VERIQORN_TEST_MINIO_URL").expect("a MinIO");
    let url = url::Url::parse(&url).unwrap();
    let port = url.port_or_known_default().unwrap().to_string();
    let shop = Shop::open(&[
        ("MINIO_ENDPOINT", url.host_str().unwrap()),
        ("MINIO_PORT", &port),
        ("MINIO_ACCESS_KEY", url.username()),
        ("MINIO_SECRET_KEY", url.password().unwrap()),
    ])
    .await;
    let result = |name: &str| {
        json!({"name": name, "status": "failed",
            "attachments": [{"name": "video", "source": "v.webm", "type": "video/webm"}],
            "steps": [{"name": "s", "attachments": [{"name": "same", "source": "v.webm", "type": "video/webm"}]}]})
        .to_string()
    };
    let video: Vec<u8> = (0..400_000_u32).map(|n| (n % 253) as u8).collect();
    let form = |name: &str, video: &[u8]| {
        upload()
            .file("a-result.json", result(name))
            .file("v.webm", video)
    };
    let objects = async || {
        let sql = r#"SELECT DISTINCT "storageBucket", "objectKey" FROM public.test_attachment
            WHERE "objectKey" IS NOT NULL AND content IS NULL"#;
        let rows = shop.db().await.query(sql, &[]).await.unwrap();
        rows.len()
    };
    let import = shop.import(&form("Pay", &video)).await;
    let id = id_of(&import);
    // Two rows have one object.
    assert_eq!(
        (objects().await, shop.count("test_attachment").await),
        (1, 2)
    );
    let results = shop.get(&format!("/{id}/results")).await;
    let old = results["items"][0]["attachments"][0].clone();
    assert_eq!(shop.content(id, &old).await.unwrap(), video);
    let place = r#"SELECT "storageType", "storageConnectionId", "storageBucket", "objectKey", size
        FROM public.test_attachment LIMIT 1"#;
    let place = shop.db().await.query_one(place, &[]).await.unwrap();
    let place = ObjectLocation::from_row(&place).unwrap().unwrap();
    assert!(place.key.starts_with(&format!("{id}/")), "{}", place.key);

    let merge = form("Pay", &video[1..]).text("parentRunId", &id.to_string());
    shop.import(&merge).await;
    let results = shop.get(&format!("/{id}/results")).await;
    assert_eq!(results["total"], 1);
    let new = &results["items"][0]["attachments"][0];
    assert_eq!(shop.content(id, new).await.unwrap(), video[1..]);
    let mut tries = 0;
    while let Ok(Some(_)) = storage::read(&shop.server.state, &place).await {
        tries += 1;
        assert!(tries < 200, "the replaced object stays");
        sleep(Duration::from_millis(50)).await;
    }

    // A failed import leaves no objects of the part that failed.
    let refuse = "ALTER TABLE public.test_result ADD CHECK (name <> 'Boom')";
    shop.db().await.batch_execute(refuse).await.unwrap();
    let refused = shop
        .refused(&shop.jobs, &shop.admin, &form("Boom", &video))
        .await;
    assert_eq!(refused, "500 INTERNAL_ERROR");
    assert_eq!(objects().await, 1);
}
