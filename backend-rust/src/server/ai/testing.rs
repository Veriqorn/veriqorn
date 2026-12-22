//! What the tests of the AI modules share.

use super::jobs;
use crate::server::{config::Config, db, state::ServerState, testing::TestServer};
use axum::{
    Router,
    body::{Bytes, to_bytes},
    extract::Request,
    http::{HeaderMap, StatusCode, header},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;

/// A server state for tests that need no database.
pub fn state(stubs: &[&Stub]) -> ServerState {
    let environment = Stub::allow(stubs);
    let config = Config::from_lookup(|name| {
        let set = environment.iter().find(|(key, _)| *key == name);
        match name {
            "DATABASE_URL" => Some("postgresql://nobody@127.0.0.1:1/none".into()),
            "JWT_SECRET" => Some("synthetic".into()),
            "NODE_ENV" => Some("test".into()),
            _ => set.map(|(_, value)| value.clone()),
        }
    })
    .unwrap();
    let pool = db::create_pool(&config.database).unwrap();
    ServerState::new(config, pool)
}

/// A directory for one test. Its parent belongs to the test too, so that the
/// test can put files outside of the directory.
pub struct Directory {
    outer: PathBuf,
    path: PathBuf,
}

impl Directory {
    pub fn new() -> Self {
        let outer = std::env::temp_dir().join(format!("veriqorn-{}", uuid::Uuid::new_v4()));
        let path = outer.join("root");
        fs::create_dir_all(&path).unwrap();
        Self { outer, path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, relative: &str, content: impl AsRef<[u8]>) {
        let path = self.path.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.outer);
    }
}

/// A request that a [`Stub`] has received.
#[derive(Clone, Debug)]
pub struct Received {
    /// The path with the query.
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Received {
    pub fn header(&self, name: &str) -> &str {
        let value = self.headers.get(name);
        value.map_or("", |value| value.to_str().unwrap())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }
}

/// An external service: a model, a connector or a Git host.
pub struct Stub {
    pub origin: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl Stub {
    /// `answer` returns the status and the body of each response.
    pub async fn start<Body: Into<Bytes>>(
        answer: impl Fn(&Received) -> (u16, Body) + Clone + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = received.clone();
        let app = Router::new().fallback(async move |request: Request| {
            let (head, body) = request.into_parts();
            let request = Received {
                path: head.uri.to_string(),
                headers: head.headers,
                body: to_bytes(body, usize::MAX).await.unwrap(),
            };
            let (status, body) = answer(&request);
            log.lock().unwrap().push(request);
            let body: Bytes = body.into();
            let kind = if body.starts_with(b"event:") {
                "text/event-stream"
            } else {
                "application/json"
            };
            let status = StatusCode::from_u16(status).unwrap();
            (status, [(header::CONTENT_TYPE, kind)], body)
        });
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            origin: format!("http://localhost:{port}"),
            received,
        }
    }

    pub fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }

    /// The environment of a server that may reach these services.
    pub fn allow(stubs: &[&Self]) -> [(&'static str, String); 2] {
        let origins: Vec<_> = stubs.iter().map(|stub| stub.origin.as_str()).collect();
        [
            ("OUTBOUND_ALLOWED_HOSTS", "localhost".into()),
            ("OUTBOUND_PRIVATE_ALLOWED_ORIGINS", origins.join(",")),
        ]
    }
}

/// The server with everything that the AI routes need.
pub struct AiServer {
    pub server: TestServer,
    pub admin: String,
}

impl AiServer {
    /// `directories` are the ones that repositories may be in.
    pub async fn start(stubs: &[&Stub], directories: &[&Directory]) -> Self {
        Self::start_with(stubs, directories, &[]).await
    }

    /// `extra` holds more environment variables.
    pub async fn start_with(
        stubs: &[&Stub],
        directories: &[&Directory],
        extra: &[(&str, &str)],
    ) -> Self {
        let roots: Vec<_> = directories
            .iter()
            .map(|directory| directory.path().to_str().unwrap())
            .collect();
        let roots = roots.join(",");
        let key = URL_SAFE_NO_PAD.encode(b"synthetic-synthetic-synthetic-12");
        let environment = Stub::allow(stubs);
        let mut environment: Vec<_> = environment
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        environment.push(("LOCAL_REPOSITORY_ROOTS", &roots));
        environment.push(("VERIQORN_STORAGE_ENCRYPTION_KEY", &key));
        environment.extend(extra);
        let server = TestServer::start_with(&environment).await;
        tokio::spawn(jobs::worker(server.state.clone()));
        let admin = server.admin().await;
        Self { server, admin }
    }

    pub async fn get(&self, path: &str) -> Value {
        self.server
            .data("GET", path, &self.admin, Value::Null)
            .await
    }

    pub async fn post(&self, path: &str, body: Value) -> Value {
        self.server.data("POST", path, &self.admin, body).await
    }

    pub async fn save(&self, setting: &str, value: Value) {
        let path = format!("/api/v1/settings/{setting}");
        self.post(&path, json!({"value": value})).await;
    }

    /// The text of a setting in the database.
    pub async fn stored(&self, setting: &str) -> String {
        let sql = "SELECT value FROM public.settings WHERE key = $1";
        let db = self.server.database.db().await;
        db.query_one(sql, &[&setting]).await.unwrap().get(0)
    }

    pub async fn execute(&self, sql: &str) {
        let db = self.server.database.db().await;
        db.batch_execute(sql).await.unwrap();
    }

    /// Creates a project and returns its id.
    pub async fn project(&self, name: &str) -> String {
        let project = self.post("/api/v1/projects", json!({"name": name})).await;
        project["id"].as_str().unwrap().to_owned()
    }

    /// Creates a user with a role in a project and signs them in.
    pub async fn member(&self, email: &str, project: &str, role: &str) -> String {
        let (id, token) = self.server.user(&self.admin, email).await;
        let path = format!("/api/v1/projects/{project}/members");
        self.post(&path, json!({"userId": id, "projectRole": role}))
            .await;
        token
    }

    /// Indexes local repositories and returns the finished job.
    pub async fn index(&self, project: &str, repositories: &[(&str, &Directory)]) -> Value {
        let entries: Vec<_> = repositories
            .iter()
            .map(|(id, directory)| json!({"id": id, "localPath": directory.path()}))
            .collect();
        // The setting without a project is the one of the system project.
        let mut setting = "aiAnalysisRepositories".to_owned();
        if project != "default" {
            setting.push_str(&format!("?projectId={project}"));
        }
        self.save(&setting, entries.into()).await;
        let body = json!({"projectId": project});
        let job = self.post("/api/v1/ai/index-jobs", body).await;
        self.finished(job["id"].as_str().unwrap()).await
    }

    /// Waits for the end of an index job.
    pub async fn finished(&self, id: &str) -> Value {
        for _ in 0..600 {
            let jobs = self.get("/api/v1/ai/index-jobs").await;
            let mut jobs = jobs.as_array().unwrap().iter();
            let job = jobs.find(|job| job["id"] == id).expect("a known job");
            if job.get("finishedAt").is_some() {
                return job.clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the index job {id} does not end");
    }
}
