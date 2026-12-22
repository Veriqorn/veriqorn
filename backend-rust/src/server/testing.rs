//! Runs the whole server against a real PostgreSQL in tests.
//!
//! These tests are ignored by default. To run them, name a database whose role
//! may create databases; every test makes its own and drops it at the end:
//!
//! ```sh
//! VERIQORN_TEST_DATABASE_URL=postgres://postgres:…@127.0.0.1:5432/postgres \
//!   cargo test --lib -- --ignored
//! ```

use super::{
    app,
    config::Config,
    db::{self, Connection},
    domains,
    http::serve::{LIMITS, serve},
    schema,
    state::ServerState,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use deadpool_postgres::Pool;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
};
use tower::ServiceExt;

pub const ADMIN_EMAIL: &str = "admin@example.test";
pub const ADMIN_PASSWORD: &str = "Synthetic-Admin-1";

const URL_VARIABLE: &str = "VERIQORN_TEST_DATABASE_URL";

/// A database of its own for one test. It is empty at first.
pub struct TestDatabase {
    server_url: String,
    /// The connection URL of this database.
    pub url: String,
    name: String,
    pub pool: Pool,
}

impl TestDatabase {
    pub async fn create() -> Self {
        let server_url = std::env::var(URL_VARIABLE)
            .unwrap_or_else(|_| panic!("{URL_VARIABLE} must name a PostgreSQL database"));
        let name = format!("veriqorn_test_{}", uuid::Uuid::new_v4().simple());
        execute(&server_url, &format!("CREATE DATABASE {name}")).await;
        let (base, query) = server_url
            .split_once('?')
            .map_or((server_url.as_str(), ""), |(base, query)| (base, query));
        let base = base.rsplit_once('/').expect("a database in the URL").0;
        let url = format!("{base}/{name}?{query}");
        Self {
            pool: db::create_pool(&config(&url, &[]).database).unwrap(),
            server_url,
            url,
            name,
        }
    }

    /// What the server does with the database at its start.
    pub async fn prepare(&self, extra: &[(&str, &str)]) -> Result<String, String> {
        schema::prepare(&self.pool, &config(&self.server_url, extra))
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn db(&self) -> Connection {
        self.pool.get().await.unwrap()
    }

    /// Returns when this many connections wait for a lock of another one.
    pub async fn wait_for_blocked(&self, connections: i64) {
        let db = self.db().await;
        let waiting = "SELECT count(*) FROM pg_stat_activity
            WHERE datname = current_database() AND cardinality(pg_blocking_pids(pid)) > 0";
        let started = Instant::now();
        loop {
            let blocked: i64 = db.query_one(waiting, &[]).await.unwrap().get(0);
            if blocked >= connections {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{blocked} of {connections} connections wait for a lock"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        // A failed test drops its database too. The runtime of the test cannot
        // wait here, so another one does it.
        self.pool.close();
        let url = self.server_url.clone();
        let statement = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        let _ = std::thread::spawn(move || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(execute(&url, &statement));
        })
        .join();
    }
}

async fn execute(url: &str, statement: &str) {
    let pool = db::create_pool(&config(url, &[]).database).unwrap();
    let client = pool.get().await.unwrap();
    client.batch_execute(statement).await.unwrap();
}

fn config(url: &str, extra: &[(&str, &str)]) -> Config {
    Config::from_lookup(|name| {
        let value = extra
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value);
        value
            .or(match name {
                "DATABASE_URL" => Some(url),
                "JWT_SECRET" => Some("synthetic"),
                "NODE_ENV" => Some("test"),
                "BACKEND_BOOTSTRAP_ADMIN_EMAIL" => Some(ADMIN_EMAIL),
                "BACKEND_BOOTSTRAP_ADMIN_PASSWORD" => Some(ADMIN_PASSWORD),
                "BACKEND_RUN_MIGRATIONS" => Some("true"),
                "BACKEND_BUN_TIME_ZONE" => Some("UTC"),
                _ => None,
            })
            .map(str::to_owned)
    })
    .unwrap()
}

/// The server with a new database and one administrator.
pub struct TestServer {
    app: Router,
    pub state: ServerState,
    pub database: TestDatabase,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(&[]).await
    }

    /// `extra` holds environment variables.
    pub async fn start_with(extra: &[(&str, &str)]) -> Self {
        let database = TestDatabase::create().await;
        database.prepare(&[]).await.unwrap();
        Self::with_environment(database, extra)
    }

    /// The server with a database that is prepared already.
    pub fn over(database: TestDatabase) -> Self {
        Self::with_environment(database, &[])
    }

    /// [`Self::over`] with environment variables.
    pub fn over_with(database: TestDatabase, extra: &[(&str, &str)]) -> Self {
        Self::with_environment(database, extra)
    }

    fn with_environment(database: TestDatabase, extra: &[(&str, &str)]) -> Self {
        let state = ServerState::new(config(&database.server_url, extra), database.pool.clone());
        Self {
            app: app(domains::routes(), state.clone()),
            state,
            database,
        }
    }

    /// The state of another server on the same database.
    pub fn another(&self, extra: &[(&str, &str)]) -> ServerState {
        let config = config(&self.database.server_url, extra);
        ServerState::new(config, self.database.pool.clone())
    }

    /// Serves the router on `listener`, for what `call` cannot do: an upgrade.
    pub fn serve_on(&self, listener: TcpListener) {
        let app = self.app.clone();
        tokio::spawn(async move {
            let (_stop, stopping) = watch::channel(false);
            serve(listener, app, LIMITS, stopping).await;
        });
    }

    /// Sends a request. `token` is a session token or an API key, or empty.
    /// `body` is JSON, or `Value::Null` for no body.
    pub async fn call(
        &self,
        method: &str,
        path: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let response = self.send(method, path, token, body).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// [`Self::call`] that leaves the body unread, for a stream of events.
    pub async fn send(&self, method: &str, path: &str, token: &str, body: Value) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if !token.is_empty() {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        self.app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap()
    }

    /// Posts a body that is not JSON.
    pub async fn post(
        &self,
        path: &str,
        token: &str,
        content_type: &str,
        body: Body,
    ) -> (StatusCode, Value) {
        let mut request = Request::post(path).header(header::CONTENT_TYPE, content_type);
        if !token.is_empty() {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let request = request.body(body).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    /// Sends a request that must succeed, and returns its `data`.
    pub async fn data(&self, method: &str, path: &str, token: &str, body: Value) -> Value {
        let (status, mut reply) = self.call(method, path, token, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {reply}");
        reply["data"].take()
    }

    /// Sends a request that must fail, and returns `<status> <error code>`.
    pub async fn refusal(&self, method: &str, path: &str, token: &str, body: Value) -> String {
        let (status, reply) = self.call(method, path, token, body).await;
        assert!(!status.is_success(), "{method} {path}: {reply}");
        let code = reply["error"]["code"].as_str().unwrap_or_default();
        format!("{} {code}", status.as_u16())
    }

    /// Like [`Self::refusal`], but `change` happens after the request was let in
    /// and before it writes: the change is open when the request starts, and is
    /// committed when the request waits for it.
    pub async fn refusal_after(
        &self,
        change: &str,
        method: &str,
        path: &str,
        token: &str,
        body: Value,
    ) -> String {
        let mut db = self.database.db().await;
        let open = db.transaction().await.unwrap();
        open.batch_execute(change).await.unwrap();
        let commit = async {
            self.database.wait_for_blocked(1).await;
            open.commit().await.unwrap();
        };
        tokio::join!(self.refusal(method, path, token, body), commit).0
    }

    pub async fn sign_in(&self, email: &str, password: &str) -> String {
        let request = Request::post("/api/v1/auth/session")
            .body(Body::from(
                json!({"email": email, "password": password}).to_string(),
            ))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{email} cannot sign in");
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        let value = cookie.split(';').next().unwrap();
        value.strip_prefix("auth_token=").unwrap().to_owned()
    }

    pub async fn admin(&self) -> String {
        self.sign_in(ADMIN_EMAIL, ADMIN_PASSWORD).await
    }

    /// Creates a user and signs them in. Returns the id and the token.
    pub async fn user(&self, admin: &str, email: &str) -> (i64, String) {
        let password = "Synthetic-User-1";
        let body = json!({"email": email, "password": password});
        let user = self.data("POST", "/api/v1/users", admin, body).await;
        let token = self.sign_in(email, password).await;
        (user["id"].as_i64().unwrap(), token)
    }
}

/// The next event of a stream, or `None` when the stream has ended.
pub async fn next_event(body: &mut Body) -> Option<String> {
    let frame = tokio::time::timeout(Duration::from_secs(30), body.frame())
        .await
        .expect("no event arrives")?;
    let data = frame.unwrap().into_data().unwrap();
    Some(String::from_utf8(data.to_vec()).unwrap())
}

/// A language model on this machine that a test drives by hand.
pub struct FakeLlm {
    listener: TcpListener,
    pub origin: String,
}

/// One request that the server sent to the model.
pub struct FakeCall {
    stream: TcpStream,
    pub body: Value,
}

impl FakeLlm {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        Self {
            listener,
            origin: format!("http://localhost:{port}"),
        }
    }

    /// A server that may reach this model and has it configured.
    pub async fn serve(&self) -> (TestServer, String) {
        let server = TestServer::start_with(&[
            ("OUTBOUND_ALLOWED_HOSTS", "localhost"),
            ("OUTBOUND_PRIVATE_ALLOWED_ORIGINS", &self.origin),
            (
                "VERIQORN_STORAGE_ENCRYPTION_KEY",
                "c3ludGhldGljLXN5bnRoZXRpYy1zeW50aGV0aWMtMTI",
            ),
        ])
        .await;
        let admin = server.admin().await;
        let connection = json!({
            "provider": "openai",
            "model": "synthetic",
            "apiKey": "synthetic-key",
            "endpointUrl": self.origin,
        });
        let path = "/api/v1/settings/aiLlmConnection";
        let body = json!({"value": connection});
        server.data("POST", path, &admin, body).await;
        (server, admin)
    }

    pub async fn accept(&self) -> FakeCall {
        let accept = tokio::time::timeout(Duration::from_secs(30), self.listener.accept());
        let (mut stream, _) = accept.await.expect("no request arrives").unwrap();
        let mut request = Vec::new();
        let body = loop {
            let mut chunk = [0; 4096];
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "incomplete request");
            request.extend_from_slice(&chunk[..read]);
            let Some(head) = request.windows(4).position(|end| end == b"\r\n\r\n") else {
                continue;
            };
            if let Ok(body) = serde_json::from_slice(&request[head + 4..]) {
                break body;
            }
        };
        FakeCall { stream, body }
    }
}

impl FakeCall {
    async fn write(&mut self, text: &str) {
        self.stream.write_all(text.as_bytes()).await.unwrap();
    }

    /// Answers with one JSON document.
    pub async fn reply(mut self, status: u16, body: Value) {
        let body = body.to_string();
        self.write(&format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ))
        .await;
    }

    pub async fn start_events(&mut self) {
        self.write(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .await;
    }

    pub async fn piece(&mut self, text: &str) {
        let data = json!({"choices": [{"delta": {"content": text}}]});
        self.write(&format!("data: {data}\n\n")).await;
    }

    pub async fn done(mut self) {
        self.write("data: [DONE]\n\n").await;
    }

    /// Returns when the server closes the connection.
    pub async fn closed(mut self) {
        let end = async { while self.stream.read(&mut [0; 64]).await.unwrap_or(0) > 0 {} };
        tokio::time::timeout(Duration::from_secs(30), end)
            .await
            .expect("the connection stays open");
    }
}
