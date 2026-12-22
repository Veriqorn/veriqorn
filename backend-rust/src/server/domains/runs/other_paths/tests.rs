//! With a real PostgreSQL, see `server/testing.rs`. The last test also needs the
//! MinIO of `server/storage/tests.rs`.

use super::*;
use crate::server::{
    storage::{self, Category, NewContent},
    testing::TestServer,
};
use axum::{
    body::{Bytes, to_bytes},
    http::{StatusCode, header},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

const SHOT: &str = "00000000-0000-4000-8000-000000000001";
const PAGE: &str = "00000000-0000-4000-8000-000000000002";
const ZIP: &str = "00000000-0000-4000-8000-000000000003";
const SECRET: &str = "synthetic-trace-secret";

/// Project `p` with run 1, project `q` with run 2, run 3 without a project, and
/// a viewer of `p`.
struct Scene {
    server: TestServer,
    admin: String,
    viewer: i64,
    token: String,
}

impl Scene {
    async fn new(extra: &[(&str, &str)]) -> Self {
        let mut environment = vec![("TRACE_TOKEN_SECRET", SECRET)];
        environment.extend_from_slice(extra);
        let server = TestServer::start_with(&environment).await;
        let admin = server.admin().await;
        let (viewer, token) = server.user(&admin, "viewer@example.test").await;
        let db = server.database.db().await;
        db.batch_execute(&format!(
            r#"
            INSERT INTO public.project (id, key, name) VALUES ('p', 'p', 'P'), ('q', 'q', 'Q');
            INSERT INTO public.project_membership ("projectId", "userId", "projectRole")
                VALUES ('p', {viewer}, 'viewer');
            INSERT INTO public.test_run (id, name, "projectId")
                VALUES (1, 'r', 'p'), (2, 'r', 'q'), (3, 'r', NULL);
            INSERT INTO public.test_result (id, name, "startTime", "endTime", "testRunId")
                SELECT ('10000000-0000-4000-8000-00000000000' || id)::uuid, 'c', now(), now(), id
                FROM public.test_run;
            INSERT INTO public.test_attachment (id, name, type, source, content, "testResultId") VALUES
                ('{SHOT}', 'shot', 'image/png', 'shot.png', 'png bytes',
                    '10000000-0000-4000-8000-000000000001'),
                ('{PAGE}', 'page', 'text/html', 'page.html', '<script>alert(1)</script>',
                    '10000000-0000-4000-8000-000000000001'),
                ('{ZIP}', 'trace', 'application/zip', 'trace.zip', 'zip bytes',
                    '10000000-0000-4000-8000-000000000001');
        "#
        ))
        .await
        .unwrap();
        drop(db);
        Self {
            server,
            admin,
            viewer,
            token,
        }
    }

    async fn get(&self, path: &str, token: &str) -> Response {
        self.server.send("GET", path, token, Value::Null).await
    }

    async fn content(&self, path: &str) -> (HeaderMap, Bytes) {
        let response = self.get(path, &self.token).await;
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(parts.status, StatusCode::OK, "{path}: {body:?}");
        (parts.headers, body)
    }

    async fn refusal(&self, path: &str, token: &str) -> String {
        self.server.refusal("GET", path, token, Value::Null).await
    }

    /// The token of a link for the viewer of `p`, as `runs/trace.rs` signs it.
    fn link(&self, project: &str, run: i32, id: &str, life: i64) -> String {
        let claims = json!({
            "runId": run, "attachmentId": id, "projectId": project,
            "userId": self.viewer.to_string(), "exp": chrono::Utc::now().timestamp() + life,
        });
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, SECRET.as_bytes());
        let signature = ring::hmac::sign(&key, payload.as_bytes());
        format!("{payload}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    fn trace(&self, project: &str, run: i32, id: &str) -> String {
        format!("/api/v1/public/traces/{}", self.link(project, run, id, 60))
    }
}

fn assert_cannot_run(headers: &HeaderMap) {
    let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(policy.starts_with("default-src 'none'"), "{policy}");
    assert!(policy.ends_with("; sandbox"), "{policy}");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_trace_link_is_for_one_account_and_one_project() {
    let scene = Scene::new(&[]).await;
    let link = scene.link("p", 1, ZIP, 60);
    for (prefix, marked) in [
        ("/api/v1/public/traces", false),
        ("/api/v1/results/traces", true),
        ("/api/v1/test-results/traces", true),
        ("/test-results/traces", false),
    ] {
        let (headers, body) = scene.content(&format!("{prefix}/{link}")).await;
        assert_eq!(body, "zip bytes");
        assert_eq!(headers[header::CONTENT_TYPE], "application/zip");
        assert_eq!(
            headers[header::CONTENT_DISPOSITION],
            "attachment; filename=\"trace.zip\""
        );
        assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
        assert_eq!(headers.contains_key("deprecation"), marked, "{prefix}");
        assert_cannot_run(&headers);
    }

    let trace = scene.trace("p", 1, ZIP);
    assert_eq!(scene.refusal(&trace, "").await, "401 AUTH_REQUIRED");
    assert_eq!(
        scene.refusal(&trace, &scene.admin).await,
        "403 TRACE_FORBIDDEN"
    );
    let expired = format!("/api/v1/public/traces/{}", scene.link("p", 1, ZIP, -1));
    for path in [format!("{trace}x"), expired] {
        for token in [scene.token.as_str(), ""] {
            assert_eq!(scene.refusal(&path, token).await, "401 TRACE_TOKEN_INVALID");
        }
    }
    // A signed link gives no role: not in another project, not to a file of
    // another run, not to a file that is no trace.
    for (path, expected) in [
        (scene.trace("q", 2, ZIP), "403 PROJECT_FORBIDDEN"),
        (scene.trace("p", 2, ZIP), "404 TRACE_NOT_FOUND"),
        (scene.trace("p", 1, "nothing"), "404 TRACE_NOT_FOUND"),
        (scene.trace("p", 1, SHOT), "403 TRACE_FORBIDDEN"),
    ] {
        assert_eq!(scene.refusal(&path, &scene.token).await, expected);
    }
    let db = scene.server.database.db().await;
    db.batch_execute("DELETE FROM public.project_membership")
        .await
        .unwrap();
    assert_eq!(
        scene.refusal(&trace, &scene.token).await,
        "403 PROJECT_FORBIDDEN"
    );
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn old_paths_check_the_project_of_the_query() {
    let scene = Scene::new(&[]).await;
    let (token, admin) = (scene.token.as_str(), scene.admin.as_str());
    let file = |run: i32, id: &str, query: &str| {
        format!("/test-results/run/{run}/attachments/{id}{query}")
    };

    let (headers, body) = scene.content(&file(1, SHOT, "?projectId=p")).await;
    assert_eq!(body, "png bytes");
    assert_eq!(headers["deprecation"], "true");
    assert_cannot_run(&headers);
    let (headers, _) = scene.content(&file(1, PAGE, "?projectId=p")).await;
    assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"page.html\""
    );
    assert_cannot_run(&headers);
    let (headers, body) = scene.content("/test-results/run/1?projectId=p").await;
    assert_eq!(headers["deprecation"], "true");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["data"]["meta"]["totalAttachments"], json!(3));
    assert_eq!(body["data"]["total"], json!(1));

    // Without a project an old path means the default one, which also has the
    // runs without a project.
    for (path, token, expected) in [
        (file(1, SHOT, ""), token, "403 PROJECT_FORBIDDEN"),
        ("/test-results/run/1".into(), token, "403 PROJECT_FORBIDDEN"),
        ("/test-results/run/1".into(), admin, "404 RUN_NOT_FOUND"),
        (file(1, SHOT, ""), admin, "404 RUN_NOT_FOUND"),
        (file(3, SHOT, ""), admin, "404 ATTACHMENT_NOT_FOUND"),
        (
            file(2, SHOT, "?projectId=q"),
            token,
            "403 PROJECT_FORBIDDEN",
        ),
        (file(2, SHOT, "?projectId=p"), token, "404 RUN_NOT_FOUND"),
        (file(1, SHOT, "?projectId=p"), "", "401 AUTH_REQUIRED"),
    ] {
        assert_eq!(scene.refusal(&path, token).await, expected, "{path}");
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL and MinIO"]
async fn a_trace_in_the_object_storage_is_streamed() {
    let url = std::env::var("VERIQORN_TEST_MINIO_URL")
        .expect("VERIQORN_TEST_MINIO_URL must name a MinIO");
    let url = url::Url::parse(&url).unwrap();
    let port = url.port_or_known_default().unwrap().to_string();
    let scene = Scene::new(&[
        ("MINIO_ENDPOINT", url.host_str().unwrap()),
        ("MINIO_PORT", &port),
        ("MINIO_ACCESS_KEY", url.username()),
        ("MINIO_SECRET_KEY", url.password().unwrap()),
    ])
    .await;
    let state = &scene.server.state;
    let zip = Bytes::from(vec![7; 3 * 1024 * 1024]);
    let batch = storage::writer(state).await.unwrap().batch();
    let saved = batch
        .save(NewContent {
            category: Category::Traces,
            folder: "1/test",
            file_name: "trace.zip",
            content_type: "application/zip",
            bytes: zip.clone(),
        })
        .await;
    batch.keep();
    let location = saved.location.unwrap();
    let db = scene.server.database.db().await;
    db.execute(
        r#"UPDATE public.test_attachment SET content = NULL, "storageType" = 'minio',
           "storageBucket" = $1, "objectKey" = $2, size = $3 WHERE id = $4::text::uuid"#,
        &[
            &location.bucket,
            &location.key,
            &i32::try_from(zip.len()).unwrap(),
            &ZIP,
        ],
    )
    .await
    .unwrap();

    let trace = scene.trace("p", 1, ZIP);
    let (headers, body) = scene.content(&trace).await;
    assert_eq!(headers[header::CONTENT_LENGTH], zip.len().to_string());
    assert!(body == zip, "{} bytes", body.len());

    storage::discard(state, vec![location]);
    for _ in 0..100 {
        if scene.get(&trace, &scene.token).await.status() == StatusCode::NOT_FOUND {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        scene.refusal(&trace, &scene.token).await,
        "404 TRACE_CONTENT_NOT_FOUND"
    );
}
