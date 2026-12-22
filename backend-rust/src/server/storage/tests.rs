//! Tests of failures with the storage of `fake.rs`, and tests with a real
//! PostgreSQL and a real MinIO. Besides the variable of `server/testing.rs` the
//! latter need the address and a user of a MinIO that may be filled with test
//! data:
//!
//! ```sh
//! VERIQORN_TEST_MINIO_URL=http://<access key>:<secret key>@127.0.0.1:9000
//! ```

use super::{
    delete::delete_all,
    fake::{Fake, Reply, answer},
    *,
};
use crate::server::{outbound, testing::TestServer};
use axum::body::to_bytes;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    task::JoinSet,
    time::{Instant, sleep},
};

const KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";
const STORAGE: &str = "/api/v1/system/storage";

struct Minio(S3);

impl Minio {
    fn from_env() -> Self {
        let url = std::env::var("VERIQORN_TEST_MINIO_URL")
            .expect("VERIQORN_TEST_MINIO_URL must name a MinIO");
        let (scheme, rest) = url.split_once("://").unwrap();
        let (user, address) = rest.rsplit_once('@').unwrap();
        let (access_key, secret_key) = user.split_once(':').unwrap();
        let certificates = std::env::var("NODE_EXTRA_CA_CERTS").ok();
        let certificates = certificates.as_deref().map(std::path::Path::new);
        Self(S3 {
            endpoint: Endpoint::parse(&format!("{scheme}://{address}")).unwrap(),
            region: None,
            credentials: Credentials {
                access_key: access_key.into(),
                secret_key: secret_key.into(),
                session_token: None,
            },
            virtual_host: false,
            guarded: false,
            network: Network::new(outbound::trust(certificates).unwrap()),
            learned_region: Arc::default(),
        })
    }

    /// The server with this MinIO as the MinIO of the installation.
    async fn server(&self) -> TestServer {
        let S3 {
            endpoint,
            credentials,
            ..
        } = &self.0;
        let port = endpoint.port.to_string();
        let certificates = std::env::var("NODE_EXTRA_CA_CERTS").unwrap_or_default();
        TestServer::start_with(&[
            ("MINIO_ENDPOINT", &endpoint.host),
            ("MINIO_PORT", &port),
            ("MINIO_USE_SSL", if endpoint.tls { "true" } else { "" }),
            ("MINIO_ACCESS_KEY", &credentials.access_key),
            ("MINIO_SECRET_KEY", &credentials.secret_key),
            ("NODE_EXTRA_CA_CERTS", &certificates),
            ("VERIQORN_STORAGE_ENCRYPTION_KEY", KEY),
        ])
        .await
    }

    async fn bucket(&self) -> String {
        let bucket = format!("veriqorn-test-{}", Uuid::new_v4().simple());
        self.0.create_bucket(&bucket).await.unwrap();
        bucket
    }

    fn request(&self, bucket: &str) -> Value {
        let S3 { credentials, .. } = &self.0;
        json!({
            "name": "Synthetic", "provider": "minio", "endpoint": self.0.endpoint.origin(),
            // Creating the bucket has shown the region.
            "region": self.0.region(),
            "bucket": bucket, "prefix": "evidence/я",
            "accessKey": credentials.access_key, "secretKey": credentials.secret_key
        })
    }
}

async fn add(server: &TestServer, admin: &str, request: Value) -> String {
    let path = format!("{STORAGE}/connections");
    let connection = server.data("POST", &path, admin, request).await;
    connection["id"].as_str().unwrap().to_owned()
}

fn action(id: &str, name: &str) -> String {
    format!("{STORAGE}/connections/{id}/{name}")
}

fn image(bytes: impl Into<Bytes>) -> NewContent<'static> {
    NewContent {
        category: Category::Screenshots,
        folder: "42/7c1f",
        file_name: "первый экран.png",
        content_type: "image/png",
        bytes: bytes.into(),
    }
}

/// Saves an image that stays in the storage.
async fn save(state: &ServerState, bytes: &'static str) -> ObjectLocation {
    let batch = writer(state).await.unwrap().batch();
    let saved = batch.save(image(bytes)).await;
    batch.keep();
    assert!(saved.content.is_none());
    saved.location.unwrap()
}

async fn content(state: &ServerState, location: &ObjectLocation) -> Option<Bytes> {
    match read(state, location).await.unwrap() {
        Some(object) => Some(object.bytes().await.unwrap()),
        None => None,
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn content_stays_readable_when_the_active_storage_changes() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    let (state, admin) = (&server.state, server.admin().await);

    // The buckets of the installation appear when they are needed.
    let first = save(state, "first").await;
    assert_eq!(first.connection_id, None);
    assert_eq!(first.bucket, "screenshots");
    assert!(first.key.starts_with("42/7c1f/") && first.key.ends_with("-первый-экран.png"));

    let bucket = minio.bucket().await;
    let id = add(&server, &admin, minio.request(&bucket)).await;
    let active = server
        .data("POST", &action(&id, "activate"), &admin, Value::Null)
        .await;
    assert_eq!(active, json!({"activeConnectionId": id}));
    let second = save(state, "second").await;
    assert_eq!(second.connection_id.as_deref(), Some(id.as_str()));
    assert_eq!(second.bucket, bucket);
    assert!(second.key.starts_with("evidence/я/screenshots/42/7c1f/"));

    // A new version does not touch the old one.
    let third = save(state, "third").await;
    assert_ne!(second.key, third.key);
    for (location, text) in [(&first, "first"), (&second, "second"), (&third, "third")] {
        assert_eq!(content(state, location).await.unwrap(), text);
    }
    delete_all(state, vec![first.clone(), second.clone()]).await;
    for location in [&first, &second] {
        assert_eq!(content(state, location).await, None);
    }
    assert_eq!(content(state, &third).await.unwrap(), "third");

    let back = action(INSTALLATION_ID, "activate");
    server.data("POST", &back, &admin, Value::Null).await;
    assert_eq!(save(state, "fourth").await.connection_id, None);
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn keys_of_bun_are_read_as_they_are() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    save(&server.state, "creates the bucket").await;
    let id = Uuid::new_v4();
    let key = format!("42/{id}-отчёт (1)+a&b=c%20'~!.png");
    let payload = Payload::new(Bytes::from_static(b"old")).await;
    minio
        .0
        .put("screenshots", &key, &payload, "image/png")
        .await
        .unwrap();

    let db = server.database.db().await;
    let insert = r#"
        INSERT INTO public.test_attachment
            (id, name, type, source, "storageType", "storageBucket", "objectKey", size)
        VALUES ($1::text::uuid, 'n', 'image/png', 's', 'minio', 'screenshots', $2, 3)
    "#;
    db.execute(insert, &[&id.to_string(), &key]).await.unwrap();
    let select = r#"
        SELECT "storageType", "storageConnectionId", "storageBucket", "objectKey", size
        FROM public.test_attachment
    "#;
    let row = db.query_one(select, &[]).await.unwrap();
    let location = ObjectLocation::from_row(&row).unwrap().unwrap();
    assert_eq!((&location.key, &location.connection_id), (&key, &None));
    assert_eq!(location.size, Some(3));
    assert_eq!(content(&server.state, &location).await.unwrap(), "old");
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn saves_choose_the_place_and_describe_the_content() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    let batch = writer(&server.state).await.unwrap().batch();
    let text = |content_type, size| NewContent {
        category: Category::Artifacts,
        folder: "42",
        file_name: "log",
        content_type,
        bytes: vec![b'a'; size].into(),
    };
    let small = batch.save(text("Text/Plain", 3)).await;
    assert_eq!(small.storage_type(), "database");
    assert_eq!(small.content.as_deref(), Some(b"aaa".as_slice()));
    let sha256 = "9834876dcfb05cb167a5c24953eba58c4ac89b1adf57f28f2f9d09af107ee8f0";
    assert_eq!((small.size, small.checksum.as_str()), (3, sha256));
    // An invalid type must not lose the upload.
    for new in [
        text("text/plain", 256 * 1024 + 1),
        text("application/pdf", 0),
        text("bad\ntype", 1),
        text("video/webm", 20 * 1024 * 1024),
    ] {
        let size = new.bytes.len();
        let saved = batch.save(new).await;
        assert_eq!((saved.storage_type(), saved.size), ("minio", size));
        let object = read(&server.state, &saved.location.unwrap()).await;
        let object = object.unwrap().unwrap();
        assert_eq!(object.size(), Some(size as u64));
        let found = to_bytes(object.into_body(), usize::MAX).await.unwrap();
        assert_eq!(found.len(), size);
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn a_failed_check_changes_nothing_and_shows_no_secret() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    let admin = server.admin().await;
    let bucket = minio.bucket().await;

    let id = add(&server, &admin, minio.request(&bucket)).await;
    let checked = server
        .data("POST", &action(&id, "check"), &admin, json!({}))
        .await;
    let settings = server.data("GET", STORAGE, &admin, Value::Null).await;
    assert_eq!(settings["activeConnectionId"], INSTALLATION_ID);
    assert_eq!(settings["credentialsEncryptionConfigured"], true);
    let shown = &settings["connections"];
    assert_eq!(shown[0]["id"], INSTALLATION_ID);
    assert_eq!(shown[1]["lastCheckedAt"], checked["checkedAt"]);
    assert_eq!(shown[1]["prefix"], "evidence/я");
    let query = "SELECT value FROM public.settings WHERE key = $1";
    let row = server.database.db().await;
    let row = row.query_one(query, &[&SETTINGS_KEY]).await.unwrap();
    for text in [settings.to_string(), row.get(0)] {
        assert!(!text.contains(&minio.0.credentials.secret_key));
    }

    let mut wrong_bucket = minio.request("veriqorn-test-missing");
    wrong_bucket["prefix"] = "".into();
    let mut wrong_secret = minio.request(&bucket);
    wrong_secret["secretKey"] = "synthetic-wrong-secret".into();
    let mut offline = minio.request(&bucket);
    offline["endpoint"] = "http://127.0.0.1:1".into();
    for request in [wrong_bucket, wrong_secret, offline] {
        let id = add(&server, &admin, request).await;
        for name in ["check", "activate"] {
            let path = action(&id, name);
            let refused = server.refusal("POST", &path, &admin, Value::Null).await;
            assert_eq!(refused, "502 STORAGE_CONNECTION_CHECK_FAILED");
        }
    }
    let settings = server.data("GET", STORAGE, &admin, Value::Null).await;
    assert_eq!(settings["activeConnectionId"], INSTALLATION_ID);
    assert_eq!(settings["connections"][2]["lastCheckedAt"], Value::Null);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn an_unknown_connection_is_reported() {
    let server = TestServer::start().await;
    let mut lost = place("a.png");
    assert!(read(&server.state, &lost).await.unwrap().is_none());
    lost.connection_id = Some("x".into());
    let error = read(&server.state, &lost).await.err().unwrap();
    assert_eq!(error.code, "STORAGE_CONNECTION_NOT_FOUND");
}

/// With a MinIO that has `MINIO_REGION`, all first uploads have a wrong signature.
#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn parallel_first_uploads_find_the_region() {
    let server = Minio::from_env().server().await;
    let batch = Arc::new(writer(&server.state).await.unwrap().batch());
    let mut uploads = JoinSet::new();
    for _ in 0..80 {
        let batch = batch.clone();
        uploads.spawn(async move { batch.save(image("parallel")).await.location.is_some() });
    }
    assert!(uploads.join_all().await.into_iter().all(|stored| stored));
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn a_batch_follows_its_transaction() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    let state = &server.state;
    let writer = writer(state).await.unwrap();
    let mut db = server.database.db().await;
    db.batch_execute("CREATE TABLE once (n int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
        .await
        .unwrap();

    let batch = writer.batch();
    let committed = batch.save(image("committed")).await.location.unwrap();
    let transaction = db.transaction().await.unwrap();
    batch.commit(transaction).await.unwrap();

    // The database refuses this commit.
    let batch = writer.batch();
    let refused = batch.save(image("refused")).await.location.unwrap();
    let transaction = db.transaction().await.unwrap();
    let insert = "INSERT INTO once VALUES (1), (1)";
    transaction.batch_execute(insert).await.unwrap();
    batch.commit(transaction).await.unwrap_err();

    // Nobody knows whether this one has worked.
    let batch = writer.batch();
    let unknown = batch.save(image("unknown")).await.location.unwrap();
    let transaction = db.transaction().await.unwrap();
    let kill = "SELECT pg_terminate_backend(pg_backend_pid())";
    transaction.batch_execute(kill).await.unwrap_err();
    batch.commit(transaction).await.unwrap_err();

    // The import fails before the commit.
    let batch = writer.batch();
    let dropped = batch.save(image("dropped")).await.location.unwrap();
    drop(batch);

    for location in [&refused, &dropped] {
        eventually(async || content(state, location).await.is_none()).await;
    }
    for location in [&committed, &unknown] {
        assert!(content(state, location).await.is_some());
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn many_deletions_read_the_connections_once() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    let (state, admin) = (&server.state, server.admin().await);
    let bucket = minio.bucket().await;
    let id = add(&server, &admin, minio.request(&bucket)).await;
    let activate = action(&id, "activate");
    server.data("POST", &activate, &admin, Value::Null).await;
    let batch = writer(state).await.unwrap().batch();
    let mut locations = Vec::new();
    for _ in 0..40 {
        locations.push(batch.save(image("x")).await.location.unwrap());
    }
    batch.keep();

    assert_eq!(server.database.pool.status().size, 1);
    let uses = async || {
        let db = server.database.db().await;
        deadpool_postgres::Object::metrics(&db).recycle_count
    };
    let before = uses().await;
    delete_all(state, locations.clone()).await;
    // One for the deletions and one for this question.
    assert_eq!(uses().await, before + 2);
    for location in &locations {
        assert!(read(state, location).await.unwrap().is_none());
    }
}

/// Adds a run with one result and one child step to the project. The attachments
/// hang on the result, or on the child step alone.
async fn run_with_attachments(
    server: &TestServer,
    project: &str,
    on_result: &[&ObjectLocation],
    on_step: &[&ObjectLocation],
) -> i32 {
    let db = server.database.db().await;
    let run: i32 = db
        .query_one(
            r#"INSERT INTO public.test_run (name, "projectId") VALUES ('run', $1) RETURNING id"#,
            &[&project],
        )
        .await
        .unwrap()
        .get(0);
    let row = db
        .query_one(
            r#"
        WITH result AS (
            INSERT INTO public.test_result (name, "startTime", "endTime", "testRunId")
            VALUES ('case', now(), now(), $1) RETURNING id
        ), parent AS (
            INSERT INTO public.test_step (name, status, stage, "startTime", "endTime", "testResultId")
            SELECT 'parent', 'passed', 'finished', now(), now(), id FROM result RETURNING id
        ), child AS (
            INSERT INTO public.test_step (name, status, stage, "startTime", "endTime", "parentStepId")
            SELECT 'child', 'passed', 'finished', now(), now(), id FROM parent RETURNING id
        )
        SELECT result.id::text, child.id::text FROM result, child
    "#,
            &[&run],
        )
        .await
        .unwrap();
    let (result, step): (String, String) = (row.get(0), row.get(1));
    let parents = [
        (on_result, Some(&result), None),
        (on_step, None, Some(&step)),
    ];
    for (locations, result, step) in parents {
        for location in locations {
            db.execute(
                r#"
            INSERT INTO public.test_attachment (name, source, type, "testResultId", "stepId",
                "storageType", "storageConnectionId", "storageBucket", "objectKey", size)
            VALUES ('a', 'a', 'image/png', $1::text::uuid, $2::text::uuid, $3, $4, $5, $6, 1)
        "#,
                &[
                    &result,
                    &step,
                    &location.provider.as_str(),
                    &location.connection_id,
                    &location.bucket,
                    &location.key,
                ],
            )
            .await
            .unwrap();
        }
    }
    run
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn deleting_a_project_deletes_only_its_own_objects() {
    let minio = Minio::from_env();
    let server = minio.server().await;
    let (state, admin) = (&server.state, server.admin().await);
    let mut projects = Vec::new();
    for name in ["Doomed", "Other"] {
        let body = json!({"name": name});
        let project = server.data("POST", "/api/v1/projects", &admin, body).await;
        projects.push(project["id"].as_str().unwrap().to_owned());
    }

    let of_result = save(state, "of a result").await;
    let of_step = save(state, "of a step").await;
    let shared = save(state, "shared").await;
    let other = save(state, "of the other project").await;
    // The same object under another name of its storage.
    let alias = ObjectLocation {
        connection_id: Some(INSTALLATION_ID.into()),
        ..shared.clone()
    };
    let run =
        run_with_attachments(&server, &projects[0], &[&of_result, &shared], &[&of_step]).await;
    run_with_attachments(&server, &projects[1], &[&other], &[&alias]).await;

    let mut db = server.database.db().await;
    let transaction = db.transaction().await.unwrap();
    let doomed = objects_of_runs(&transaction, &[run]).await.unwrap();
    let mut keys: Vec<&str> = doomed
        .iter()
        .map(|location| location.key.as_str())
        .collect();
    keys.sort_unstable();
    let mut expected = [of_result.key.as_str(), of_step.key.as_str()];
    expected.sort_unstable();
    assert_eq!(keys, expected);
    transaction.rollback().await.unwrap();
    drop(db);

    let path = format!("/api/v1/projects/{}?permanent=true", projects[0]);
    server.data("DELETE", &path, &admin, Value::Null).await;
    for location in [&of_result, &of_step] {
        eventually(async || content(state, location).await.is_none()).await;
    }
    // A wrong deletion would run next to the others.
    sleep(Duration::from_millis(500)).await;
    for location in [&shared, &other] {
        assert!(content(state, location).await.is_some());
    }
}

async fn eventually(check: impl AsyncFn() -> bool) {
    for _ in 0..200 {
        if check().await {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("it has not happened");
}

// Failures. The clock of these tests is paused, so they do not wait.

const ID: &str = "0b7f1a52-3f0f-4d53-9f0c-1d2e3f405162";

fn place(name: &str) -> ObjectLocation {
    ObjectLocation {
        provider: Provider::Minio,
        connection_id: None,
        bucket: "screenshots".into(),
        key: format!("42/{ID}-{name}"),
        size: Some(1000),
    }
}

fn places(count: usize) -> Vec<ObjectLocation> {
    (0..count).map(|n| place(&n.to_string())).collect()
}

/// A writer without the settings of a database.
fn writer_for(state: &ServerState) -> Writer {
    let client = state.storage.installation.clone().unwrap();
    Writer(Arc::new(Shared {
        state: state.clone(),
        target: Some(Target {
            client,
            connection: None,
        }),
        failures: AtomicUsize::new(0),
    }))
}

fn endless(head: &str, pause: Duration) -> Reply {
    Reply::Drip(format!("HTTP/1.1 {head}\r\n\r\n"), &[b'x'; 100], pause)
}

#[tokio::test(start_paused = true)]
async fn an_answer_has_a_limit_for_every_operation() {
    let second = Duration::from_secs(1);
    let fake = Fake::new(
        |_| true,
        move |request| match request.line.as_str() {
            "GET /b/declared" => answer(200, &"x".repeat(33)),
            "GET /b/exact" => answer(200, &"x".repeat(32)),
            "PUT /b/refused" => endless("403 X\r\ntransfer-encoding: identity", second),
            _ => endless("200 X", second),
        },
    );
    let state = fake.state();
    let s3 = state.storage.installation.clone().unwrap();
    let larger = "the object is larger than expected";

    let exact = s3.get("b", "exact", 32).await.unwrap();
    assert_eq!(exact.bytes().await.unwrap().len(), 32);
    let declared = s3.get("b", "declared", 32).await.err().unwrap();
    assert_eq!(declared.to_string(), larger);
    let endless = s3.get("b", "endless", 1000).await.unwrap();
    assert_eq!(endless.bytes().await.err().unwrap().to_string(), larger);

    // Nobody waits for the end of these answers.
    let start = Instant::now();
    let payload = Payload::new(Bytes::from_static(b"x")).await;
    s3.put("b", "stored", &payload, "x/y").await.unwrap();
    s3.delete("b", "deleted").await.unwrap();
    assert!(start.elapsed() < second);
    let refused = s3.put("b", "refused", &payload, "x/y").await.unwrap_err();
    assert_eq!(refused.to_string(), "HTTP 403 ");
    assert!(start.elapsed() < Duration::from_secs(40));

    // The limit of a read is the size in the row.
    let object = read(&state, &place("endless")).await.unwrap().unwrap();
    let error = object.bytes().await.err().unwrap();
    assert_eq!(error.code, "STORAGE_READ_FAILED");
    let object = read(&state, &place("endless")).await.unwrap().unwrap();
    assert!(to_bytes(object.into_body(), usize::MAX).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_transfer_ends_in_time_and_a_slow_reader_does_not_break_it() {
    let drip = Duration::from_secs(29);
    let fake = Fake::new(
        |_| true,
        move |request| match request.line.as_str() {
            "GET /b/silent" => Reply::Silence,
            "GET /b/drip" => endless("200 X\r\ncontent-length: 100000", drip),
            _ => answer(200, &"x".repeat(100_000)),
        },
    );
    let s3 = fake.state().storage.installation.clone().unwrap();
    let start = Instant::now();
    let silent = s3.get("b", "silent", 1).await.err().unwrap();
    assert_eq!(silent.to_string(), "connection lost: timed out");
    assert!(start.elapsed() < Duration::from_secs(61));

    // Every pause is short enough, but all of them together are too long.
    let start = Instant::now();
    let slow = s3.get("b", "drip", 1_000_000).await.unwrap();
    let error = slow.bytes().await.err().unwrap();
    assert_eq!(error.to_string(), "connection lost: timed out");
    assert!(start.elapsed() < Duration::from_secs(31));

    let mut object = s3.get("b", "object", 1_000_000).await.unwrap();
    let mut length = 0;
    while let Some(frame) = std::future::poll_fn(|context| {
        axum::body::HttpBody::poll_frame(std::pin::Pin::new(&mut object), context)
    })
    .await
    {
        length += frame.unwrap().data_ref().unwrap().len();
        sleep(Duration::from_secs(100)).await;
    }
    assert_eq!(length, 100_000);
}

#[tokio::test(start_paused = true)]
async fn every_parallel_request_follows_the_region_once() {
    let handle = |request: &fake::Request| {
        let expected = if request.line.ends_with("/moving") {
            "another-region"
        } else {
            "eu-west-1"
        };
        if request.region == expected && expected == "eu-west-1" {
            return answer(200, "");
        }
        let code = "AuthorizationHeaderMalformed";
        let error = format!("<Error><Code>{code}</Code><Region>{expected}</Region></Error>");
        answer(400, &error)
    };
    let fake = Fake::new(|_| true, handle);
    let s3 = fake.state().storage.installation.clone().unwrap();
    let payload = Payload::new(Bytes::from_static(b"x")).await;
    let mut uploads = JoinSet::new();
    for n in 0..80 {
        let (s3, payload) = (s3.clone(), payload.clone());
        uploads.spawn(async move { s3.put("b", &n.to_string(), &payload, "x/y").await.is_ok() });
    }
    assert!(uploads.join_all().await.into_iter().all(|stored| stored));
    assert_eq!(s3.region(), "eu-west-1");

    // A storage that is never content does not cause a loop.
    let before = fake.dials();
    s3.put("b", "moving", &payload, "x/y").await.unwrap_err();
    assert_eq!(fake.dials(), before + 2);
    // The region can change again.
    s3.put("b", "x", &payload, "x/y").await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn deletions_are_bounded_and_stop_at_an_outage() {
    let fake = Fake::new(|_| true, |_| answer(204, ""));
    let state = fake.state();
    tokio::join!(
        delete_all(&state, places(50)),
        delete_all(&state, places(50)),
        delete_all(&state, places(50)),
    );
    assert_eq!(fake.count("DELETE /screenshots/42/"), 150);
    assert_eq!(fake.peak(), delete::PARALLEL);

    let offline = Fake::new(|_| false, |_| Reply::Hangup);
    let start = Instant::now();
    delete_all(&offline.state(), places(1000)).await;
    assert!(offline.dials() <= 2 * delete::PARALLEL);
    assert!(start.elapsed() < Duration::from_secs(1));

    let silent = Fake::new(|_| true, |_| Reply::Silence);
    let start = Instant::now();
    delete_all(&silent.state(), places(1000)).await;
    assert!(silent.dials() <= 2 * delete::PARALLEL);
    assert!(start.elapsed() < Duration::from_secs(61));

    // One object that is refused does not stop the others.
    let refusing = Fake::new(|_| true, |_| answer(403, ""));
    delete_all(&refusing.state(), places(20)).await;
    assert_eq!(refusing.dials(), 20);
}

#[tokio::test(start_paused = true)]
async fn a_lost_client_does_not_stop_deletions() {
    let fake = Fake::new(|_| true, |_| answer(204, ""));
    let state = fake.state();
    let request = tokio::spawn(async move {
        discard(&state, places(30));
        std::future::pending::<()>().await;
    });
    sleep(Duration::from_millis(1)).await;
    request.abort();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.count("DELETE"), 30);
}

#[tokio::test(start_paused = true)]
async fn an_upload_without_an_answer_is_deleted() {
    let hangup = |request: &fake::Request| match request.line.starts_with("PUT") {
        true => Reply::Hangup,
        false => answer(204, ""),
    };
    // Also when the second attempt does not even get a connection.
    for lost_connection in [0, 2] {
        let fake = Fake::new(move |number| number != lost_connection, hangup);
        let batch = writer_for(&fake.state()).batch();
        let saved = batch.save(image("kept")).await;
        assert_eq!(saved.storage_type(), "database");
        assert_eq!(saved.content.unwrap(), "kept");
        sleep(Duration::from_secs(1)).await;
        let requests = fake.requests();
        let (upload, deletion) = (&requests[0], requests.last().unwrap());
        assert_eq!(upload[3..], deletion[6..]);
        assert_eq!(fake.count("DELETE"), 1);
        batch.keep();
    }
    // A clear refusal leaves nothing to delete.
    let fake = Fake::new(|_| true, |_| answer(403, ""));
    let batch = writer_for(&fake.state()).batch();
    assert!(batch.save(image("kept")).await.location.is_none());
    drop(batch);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_batch_deletes_what_was_not_kept() {
    let handle = |request: &fake::Request| match request.line.contains("silent") {
        true => Reply::Silence,
        false => answer(200, ""),
    };
    let fake = Fake::new(|_| true, handle);
    let writer = writer_for(&fake.state());
    let kept = writer.batch();
    kept.save(image("a")).await.location.unwrap();
    kept.keep();
    let dropped = writer.batch();
    dropped.save(image("b")).await.location.unwrap();
    dropped.save(image("c")).await.location.unwrap();
    drop(dropped);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.count("DELETE"), 2);

    // The client goes away in the middle of an upload.
    let batch = writer.batch();
    let import = tokio::spawn(async move {
        let mut new = image("d");
        new.file_name = "silent";
        batch.save(new).await
    });
    sleep(Duration::from_secs(1)).await;
    import.abort();
    sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.count("DELETE"), 3);
}

#[tokio::test(start_paused = true)]
async fn an_import_gives_a_storage_up_after_failures_in_a_row() {
    let offline = Fake::new(|_| false, |_| Reply::Hangup);
    let batch = writer_for(&offline.state()).batch();
    for _ in 0..1000 {
        let saved = batch.save(image("kept")).await;
        assert_eq!(saved.content.unwrap(), "kept");
    }
    // Two attempts of the first upload.
    assert_eq!(offline.dials(), 2);

    // Lost answers: the good upload between them starts the count again.
    let handle = |request: &fake::Request| match request.line.contains("lost") {
        true => Reply::Hangup,
        false => answer(200, ""),
    };
    let fake = Fake::new(|_| true, handle);
    let batch = writer_for(&fake.state()).batch();
    let mut stored = Vec::new();
    for file_name in ["lost", "good", "lost", "good", "lost", "lost", "good"] {
        let mut new = image("x");
        new.file_name = file_name;
        stored.push(batch.save(new).await.location.is_some());
    }
    assert_eq!(stored, [false, true, false, true, false, false, false]);
    batch.keep();
}

#[test]
fn the_log_names_an_object_without_its_file_name() {
    let mut location = place("Private name.png");
    let shown = format!("connection legacy-minio, bucket screenshots, key 42/{ID}…");
    assert_eq!(location.to_string(), shown);
    location.key = "42/я-private".into();
    location.connection_id = Some("c1".into());
    let shown = "connection c1, bucket screenshots, key 42/…";
    assert_eq!(location.to_string(), shown);
    location.key = "private".into();
    assert!(!location.to_string().contains("private"));
}

#[test]
fn object_keys_are_new_and_fit_the_column() {
    let key = new_key("42/id", " a/b\\..: trace?.zip ");
    let (folder, name) = key.rsplit_once('/').unwrap();
    assert_eq!(folder, "42/id");
    assert_eq!(&name[36..], "-a-b-..-trace-.zip");
    assert_ne!(key, new_key("42/id", " a/b\\..: trace?.zip "));
    assert!(new_key("", "").len() == 37);

    let long = new_key("42", &format!("{}.zip", "я".repeat(500)));
    assert!(long.ends_with("я.zip") && long.len() <= 3 + 37 + MAX_FILE_NAME);
    assert_eq!(new_key(&"p".repeat(980), &"n".repeat(50)).len(), MAX_KEY);
}

#[test]
fn only_small_text_stays_inline() {
    assert!(stays_inline("text/csv", 10, 10));
    assert!(stays_inline("Application/JSON", 1, 10));
    assert!(!stays_inline("text/plain", 11, 10));
    for binary in [
        "image/svg+xml",
        "application/zip",
        "application/octet-stream",
        "",
    ] {
        assert!(!stays_inline(binary, 1, 10), "{binary}");
    }
}
