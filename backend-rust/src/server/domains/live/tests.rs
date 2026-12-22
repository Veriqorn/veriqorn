//! Tests of the limits and the origin check, and tests with a real PostgreSQL
//! over real connections, see `server/testing.rs`.

use super::*;
use crate::server::{events::RunEventKind, testing::TestServer};
use axum::http::HeaderValue;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Instant};
use tokio::net::{TcpSocket, TcpStream};
use tokio_tungstenite::{
    WebSocketStream, client_async,
    tungstenite::{self, client::IntoClientRequest},
};

/// The origin that the server allows without any configuration.
const FRONTEND: &str = "http://localhost:3000";
const BUFFER: u32 = 4096;

#[test]
fn the_process_has_a_limit_of_connections_too() {
    let live = LiveState::default();
    let accounts = i32::try_from(CONNECTIONS / PER_ACCOUNT + 1).unwrap();
    let mut taken = Vec::new();
    for account in 0..accounts {
        while taken.len() < CONNECTIONS && live.take(account).is_ok() {
            taken.push(account);
        }
    }
    assert_eq!(taken.len(), CONNECTIONS);
    let refused = live.take(accounts).unwrap_err();
    assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.code, "LIVE_CONNECTION_LIMIT");
    let refused = live.take(0).unwrap_err();
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);

    taken.into_iter().for_each(|account| live.release(account));
    assert_eq!(live.open().total, 0);
    assert!(live.open().accounts.is_empty());
}

#[test]
fn a_page_of_another_site_is_not_let_in() {
    let config = Config::from_lookup(|name| {
        let value = match name {
            "DATABASE_URL" => "postgresql://nobody@127.0.0.1:1/none",
            "JWT_SECRET" => "synthetic",
            "NODE_ENV" => "test",
            "CORS_ORIGINS" => "https://app.example.test",
            _ => return None,
        };
        Some(value.to_owned())
    })
    .unwrap();
    let allows = |origin: Option<&str>, host: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        check_origin(&config, &headers).is_ok()
    };
    let api = "api.example.test";
    assert!(allows(None, api));
    assert!(allows(Some("https://app.example.test"), api));
    // Served by the same host, directly or through a proxy.
    assert!(allows(Some("https://api.example.test"), api));
    assert!(allows(Some("http://localhost:8080"), "localhost:8080"));
    for foreign in [
        "https://attacker.test",
        "https://app.example.test.attacker.test",
        "https://api.example.test.attacker.test",
        "https://api.example.test:8443",
        "http://app.example.test",
        "file://api.example.test",
        "api.example.test",
        "null",
        "",
    ] {
        assert!(!allows(Some(foreign), api), "{foreign}");
    }
}

struct Live {
    server: TestServer,
    admin: String,
    address: SocketAddr,
}

impl Live {
    async fn start() -> Self {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        // Small buffers, so a client that stops reading is noticed soon.
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_send_buffer_size(BUFFER).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(128).unwrap();
        let address = listener.local_addr().unwrap();
        server.serve_on(listener);
        Self {
            server,
            admin,
            address,
        }
    }

    /// The connection, or `<status> <error code>` of the refusal.
    async fn open(&self, path: &str, headers: &[(&'static str, &str)]) -> Result<Socket, String> {
        let url = format!("ws://{}{path}", self.address);
        let mut request = url.into_client_request().unwrap();
        for (name, value) in headers {
            let value = HeaderValue::from_str(value).unwrap();
            request.headers_mut().insert(*name, value);
        }
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(BUFFER).unwrap();
        let stream = socket.connect(self.address).await.unwrap();
        match client_async(request, stream).await {
            Ok((socket, _)) => Ok(Socket(socket)),
            Err(tungstenite::Error::Http(response)) => {
                let status = response.status().as_u16();
                let body = response.into_body().unwrap_or_default();
                let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                let code = body["error"]["code"].as_str().unwrap_or_default();
                Err(format!("{status} {code}"))
            }
            Err(error) => panic!("{error}"),
        }
    }

    /// Connects like the frontend: with the session cookie, from its page.
    async fn page(&self, token: &str) -> Socket {
        let cookie = format!("theme=dark; auth_token={token}");
        let headers = [("cookie", cookie.as_str()), ("origin", FRONTEND)];
        self.open("/ws", &headers).await.unwrap()
    }

    /// Connects like a script: with a bearer token or key.
    async fn script(&self, token: &str) -> Result<Socket, String> {
        let bearer = format!("Bearer {token}");
        self.open("/ws", &[("authorization", &bearer)]).await
    }

    async fn project(&self, name: &str) -> String {
        let body = json!({"name": name});
        let project = self
            .server
            .data("POST", "/api/v1/projects", &self.admin, body);
        project.await["id"].as_str().unwrap().to_owned()
    }

    async fn join(&self, project: &str, user: i64) {
        let path = format!("/api/v1/projects/{project}/members");
        let member = json!({"userId": user, "projectRole": "viewer"});
        self.server.data("POST", &path, &self.admin, member).await;
    }

    fn publish(&self, project: &str, run: i32) {
        let events = &self.server.state.events;
        events.publish(RunEventKind::Updated, project, run);
    }

    fn connections(&self) -> usize {
        self.server.state.live.open().total
    }

    async fn wait_for_connections(&self, count: usize) {
        let started = Instant::now();
        while self.connections() != count {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{} connections stay open",
                self.connections()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

struct Socket(WebSocketStream<TcpStream>);

impl Socket {
    /// The next message that is not a ping, or `None` at the end.
    async fn next(&mut self) -> Option<tungstenite::Message> {
        let next = async {
            loop {
                match self.0.next().await {
                    Some(Ok(tungstenite::Message::Ping(_))) => {}
                    Some(Ok(message)) => return Some(message),
                    Some(Err(_)) | None => return None,
                }
            }
        };
        timeout(Duration::from_secs(30), next)
            .await
            .expect("no message arrives")
    }

    async fn event(&mut self) -> Value {
        match self.next().await {
            Some(tungstenite::Message::Text(text)) => serde_json::from_str(&text).unwrap(),
            other => panic!("expected an event, got {other:?}"),
        }
    }

    /// The reason of the close. No event may come before it.
    async fn closed(&mut self) -> String {
        match self.next().await {
            Some(tungstenite::Message::Close(Some(frame))) => {
                format!("{} {}", u16::from(frame.code), frame.reason)
            }
            other => panic!("expected a close, got {other:?}"),
        }
    }

    async fn send(&mut self, text: impl Into<String>) -> bool {
        let message = tungstenite::Message::text(text.into());
        self.0.send(message).await.is_ok()
    }
}

fn about(event: &str, project: &str, run: &Value) -> Value {
    json!({"event": event, "data": {"id": run, "projectId": project}})
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn users_get_the_events_of_the_projects_they_may_see() {
    let live = Live::start().await;
    let (server, admin) = (&live.server, &live.admin);
    let (mine, other) = (live.project("Mine").await, live.project("Other").await);
    let (member, token) = server.user(admin, "member@example.test").await;
    live.join(&mine, member).await;
    let key = json!({"name": "watch"});
    let key = server
        .data("POST", "/api/v1/me/api-keys", &token, key)
        .await;

    let mut page = live.page(&token).await;
    let mut with_key = live.script(key["key"].as_str().unwrap()).await.unwrap();
    let mut all = live.script(admin).await.unwrap();
    // What clients of the Bun backend may send, and nonsense.
    let subscribe = json!({"event": "subscribeToTestRun", "testRunId": 1});
    assert!(page.send(subscribe.to_string()).await);
    assert!(page.send("not json").await);

    let start = |project: &str| {
        let path = format!("/api/v1/projects/{project}/runs");
        async move {
            let body = json!({"name": "nightly"});
            server.data("POST", &path, admin, body).await["id"].take()
        }
    };
    let hidden = start(&other).await;
    let run = start(&mine).await;
    let complete = format!("/api/v1/projects/{mine}/runs/{run}/complete");
    server.data("POST", &complete, admin, Value::Null).await;

    for socket in [&mut page, &mut with_key] {
        assert_eq!(socket.event().await, about("testRunStarted", &mine, &run));
        assert_eq!(socket.event().await, about("testRunFinished", &mine, &run));
    }
    assert_eq!(all.event().await, about("testRunStarted", &other, &hidden));
    assert_eq!(all.event().await, about("testRunStarted", &mine, &run));
    assert_eq!(all.event().await, about("testRunFinished", &mine, &run));
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn only_a_signed_in_user_from_an_own_page_gets_in() {
    let live = Live::start().await;
    let admin = live.admin.as_str();
    let cookie = format!("auth_token={admin}");
    let refused = async |path: &str, headers: &[(&'static str, &str)]| {
        live.open(path, headers).await.err().expect("refused")
    };

    assert_eq!(refused("/ws", &[]).await, "401 AUTH_REQUIRED");
    let query = format!("/ws?token={admin}");
    assert_eq!(refused(&query, &[]).await, "401 AUTH_REQUIRED");
    let forged = [("cookie", "auth_token=forged")];
    assert_eq!(refused("/ws", &forged).await, "401 AUTH_INVALID");
    let key = [("authorization", "Bearer qarp_unknown")];
    assert_eq!(refused("/ws", &key).await, "401 AUTH_INVALID");
    for origin in ["https://attacker.test", "null", "http://127.0.0.1:1"] {
        let headers = [("cookie", cookie.as_str()), ("origin", origin)];
        assert_eq!(refused("/ws", &headers).await, "403 ORIGIN_FORBIDDEN");
    }
    assert_eq!(live.connections(), 0);

    let own = format!("http://{}", live.address);
    for origin in [FRONTEND, own.as_str()] {
        let headers = [("cookie", cookie.as_str()), ("origin", origin)];
        let _socket = live.open("/ws/", &headers).await.unwrap();
    }
    live.wait_for_connections(0).await;

    // A request that asks for no upgrade.
    let (status, _) = live.server.call("GET", "/ws", admin, Value::Null).await;
    assert!(status.is_client_error(), "{status}");
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn access_is_checked_again_for_every_event() {
    let live = Live::start().await;
    let (server, admin) = (&live.server, &live.admin);
    let (first, second) = (live.project("First").await, live.project("Second").await);
    let (member, token) = server.user(admin, "member@example.test").await;
    live.join(&first, member).await;
    let mut page = live.page(&token).await;

    live.publish(&second, 1);
    live.publish(&first, 2);
    assert_eq!(page.event().await["data"]["id"], 2);

    // A role that is given later counts at once.
    live.join(&second, member).await;
    live.publish(&second, 3);
    assert_eq!(page.event().await["data"]["id"], 3);

    let membership = format!("/api/v1/projects/{first}/members/{member}");
    server.data("DELETE", &membership, admin, Value::Null).await;
    live.publish(&first, 4);
    live.publish(&second, 5);
    assert_eq!(page.event().await["data"]["id"], 5);

    let project = format!("/api/v1/projects/{second}");
    let archive = json!({"isArchived": true});
    server.data("PATCH", &project, admin, archive).await;
    live.publish(&second, 6);
    live.join(&first, member).await;
    live.publish("no-such-project", 7);
    live.publish(&first, 8);
    assert_eq!(page.event().await["data"]["id"], 8);
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_connection_ends_with_its_session_or_key() {
    let live = Live::start().await;
    let (server, admin) = (&live.server, &live.admin);
    let project = live.project("Shop").await;
    let (member, token) = server.user(admin, "member@example.test").await;
    live.join(&project, member).await;
    const ENDED: &str = "1008 Authentication failed";

    // The event after the logout does not arrive.
    let mut page = live.page(&token).await;
    server
        .data("DELETE", "/api/v1/auth/session", &token, Value::Null)
        .await;
    live.publish(&project, 1);
    assert_eq!(page.closed().await, ENDED);

    // Without any event the heartbeat notices it.
    let password = "Synthetic-User-1";
    let token = server.sign_in("member@example.test", password).await;
    let key = json!({"name": "watch"});
    let key = server
        .data("POST", "/api/v1/me/api-keys", &token, key)
        .await;
    let mut with_key = live.script(key["key"].as_str().unwrap()).await.unwrap();
    let path = format!("/api/v1/me/api-keys/{}", key["id"]);
    server.data("DELETE", &path, &token, Value::Null).await;
    assert_eq!(with_key.closed().await, ENDED);

    // A session that expires while the connection is open.
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap();
    let version: i32 = live
        .server
        .database
        .db()
        .await
        .query_one(
            r#"SELECT "sessionVersion" FROM public."user" WHERE id = $1"#,
            &[&i32::try_from(member).unwrap()],
        )
        .await
        .unwrap()
        .get(0);
    let claims = json!({
        "sub": member.to_string(), "sv": version, "iat": now, "exp": now + 3,
        "iss": server.state.config.jwt_issuer, "aud": server.state.config.jwt_audience,
    });
    let mut short = live
        .page(&server.state.sessions.sign(&claims.to_string()))
        .await;
    live.publish(&project, 2);
    assert_eq!(short.event().await["data"]["id"], 2);
    assert_eq!(short.closed().await, ENDED);

    let mut deleted = live.page(&token).await;
    let path = format!("/api/v1/users/{member}");
    server.data("DELETE", &path, admin, Value::Null).await;
    assert_eq!(deleted.closed().await, ENDED);
    live.wait_for_connections(0).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn connections_and_messages_are_limited() {
    let live = Live::start().await;
    let (server, admin) = (&live.server, &live.admin);
    let (_, other) = server.user(admin, "member@example.test").await;

    let mut open = Vec::new();
    for _ in 0..PER_ACCOUNT {
        open.push(live.script(admin).await.unwrap());
    }
    let refused = live.script(admin).await.err().expect("refused");
    assert_eq!(refused, "429 LIVE_CONNECTION_LIMIT");
    drop(live.script(&other).await.unwrap());
    open.pop();
    live.wait_for_connections(PER_ACCOUNT - 1).await;
    open.push(live.script(admin).await.unwrap());
    open.clear();
    live.wait_for_connections(0).await;

    let mut large = live.script(admin).await.unwrap();
    large.send("x".repeat(MAX_MESSAGE + 1)).await;
    assert!(!matches!(
        large.next().await,
        Some(tungstenite::Message::Text(_))
    ));
    live.wait_for_connections(0).await;

    let mut flood = live.script(admin).await.unwrap();
    for _ in 0..=MESSAGES_PER_MINUTE {
        flood.send("{}").await;
    }
    assert_eq!(flood.closed().await, "1008 Too many messages");
    live.wait_for_connections(0).await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL"]
async fn a_slow_client_is_dropped_and_a_late_one_goes_on() {
    let live = Live::start().await;

    // More events at once than the server keeps for a connection.
    let mut page = live.page(&live.admin).await;
    for run in 0..1000 {
        live.publish("default", run);
    }
    live.publish("default", 5000);
    while page.event().await["data"]["id"] != 5000 {}
    drop(page);
    live.wait_for_connections(0).await;

    let _silent = live.script(&live.admin).await.unwrap();
    let started = Instant::now();
    while live.connections() > 0 {
        live.publish("default", 1);
        tokio::time::sleep(Duration::from_millis(1)).await;
        // Well before the client counts as silent.
        assert!(started.elapsed() < SILENCE * 3 / 4, "still open");
    }
}
