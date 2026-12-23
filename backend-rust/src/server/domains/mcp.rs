//! Model Context Protocol: JSON-RPC over HTTP with server-sent events.
//!
//! A stream belongs to the account that opened it. Every message is a request of
//! its own, so sign-in and project access are checked for each, and again before
//! an answer leaves the server.
//!
//! This is the transport HTTP+SSE of the protocol version 2024-11-05, the one that
//! Bun had. A client opens the stream and posts to the address that the stream
//! names, without a change. So this address carries the project of the stream.

use crate::server::{
    ai::{
        catalog,
        search::{self, Evidence, Query},
    },
    auth::{
        CurrentUser,
        project::{self, DEFAULT_PROJECT_ID, ProjectRole},
        session::{self, PlatformRole},
    },
    error::HttpError,
    http::{
        cookies, ok,
        sse::{EventSender, event, event_stream},
    },
    llm,
    routes::Routes,
    state::ServerState,
    validation,
};
use axum::{
    body::Bytes,
    extract::{FromRequest, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::{Semaphore, oneshot};
use url::form_urlencoded;
use uuid::Uuid;

const STREAM: &str = "/api/v1/mcp/sse";
const MESSAGES: &str = "/api/v1/mcp/messages";
const OLD_STREAM: &str = "/mcp/sse";
const OLD_MESSAGES: &str = "/mcp/message";

const PROTOCOL_VERSION: &str = "2024-11-05";
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Open streams of one account. A further one closes the oldest.
const SESSIONS_PER_USER: usize = 8;
const SESSIONS: usize = 1000;
/// Searches that hold an index catalog in memory at once.
const SEARCHES: usize = 2;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

pub fn routes() -> Routes {
    Routes::default()
        .get(STREAM, open_stream)
        .post(MESSAGES, receive)
        .legacy(Method::GET, OLD_STREAM, STREAM, open_stream)
        .legacy(Method::POST, OLD_MESSAGES, MESSAGES, receive)
}

/// The open streams of this process.
pub struct McpState {
    sessions: Mutex<Sessions>,
    searches: Semaphore,
}

impl Default for McpState {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            searches: Semaphore::new(SEARCHES),
        }
    }
}

#[derive(Default)]
struct Sessions {
    open: HashMap<Uuid, Session>,
    opened: u64,
}

struct Session {
    owner: i32,
    /// The credential that opened the stream. It must stay valid.
    token: String,
    events: EventSender,
    order: u64,
    /// Dropped with the session, which ends its heartbeat task.
    _removed: oneshot::Sender<()>,
}

impl McpState {
    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn open(
        &self,
        owner: i32,
        token: String,
        events: EventSender,
    ) -> Result<(Uuid, oneshot::Receiver<()>), HttpError> {
        let mut sessions = self.sessions();
        let mut own: Vec<(u64, Uuid)> = sessions
            .open
            .iter()
            .filter(|(_, session)| session.owner == owner)
            .map(|(id, session)| (session.order, *id))
            .collect();
        own.sort_unstable();
        for (_, id) in own
            .iter()
            .take((own.len() + 1).saturating_sub(SESSIONS_PER_USER))
        {
            sessions.open.remove(id);
        }
        if sessions.open.len() >= SESSIONS {
            return Err(HttpError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP_SESSION_LIMIT",
                "Too many open MCP sessions",
            ));
        }
        sessions.opened += 1;
        let order = sessions.opened;
        let id = Uuid::new_v4();
        let (removed, on_removal) = oneshot::channel();
        sessions.open.insert(
            id,
            Session {
                owner,
                token,
                events,
                order,
                _removed: removed,
            },
        );
        Ok((id, on_removal))
    }

    fn close(&self, id: Uuid) {
        self.sessions().open.remove(&id);
    }

    /// The stream `id` if `owner` opened it.
    fn find(&self, id: Uuid, owner: i32) -> Option<(EventSender, String)> {
        self.sessions()
            .open
            .get(&id)
            .filter(|session| session.owner == owner)
            .map(|session| (session.events.clone(), session.token.clone()))
    }
}

fn permit(user: &CurrentUser) -> Result<(), HttpError> {
    if user.role == PlatformRole::KbViewer {
        Err(HttpError::forbidden(
            "MCP_FORBIDDEN",
            "MCP is not available to knowledge-base viewers",
        ))
    } else {
        Ok(())
    }
}

/// Signs `token` in again, so that a withdrawn right has effect at once.
async fn still_permitted(state: &ServerState, token: &str, owner: i32) -> Result<(), HttpError> {
    let user = session::authenticate(state, token).await?;
    if user.id != owner {
        return Err(HttpError::unauthorized(
            "AUTH_INVALID",
            "Authentication failed",
        ));
    }
    permit(&user)
}

fn token_of(headers: &HeaderMap) -> Result<String, HttpError> {
    cookies::read_token(headers)
        .map(str::to_owned)
        .ok_or_else(|| HttpError::unauthorized("AUTH_REQUIRED", "Authentication is required"))
}

async fn open_stream(
    State(state): State<ServerState>,
    user: CurrentUser,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    permit(&user)?;
    let token = token_of(&headers)?;
    let query = validation::query(&uri);
    let requested = query["projectId"].as_str().unwrap_or_default().trim();
    // Without a project here, the client may still name one with each message.
    let project = if requested.is_empty() {
        None
    } else {
        Some(check_project(&state, &user, requested).await?)
    };
    let (events, response) = event_stream();
    let (id, mut removed) = state.mcp.open(user.id, token.clone(), events.clone())?;
    let mut endpoint = format!("{MESSAGES}?sessionId={id}");
    if let Some(project) = project {
        let encoded: String = form_urlencoded::byte_serialize(project.as_bytes()).collect();
        endpoint.push_str(&format!("&projectId={encoded}"));
    }
    events.try_send(event(Some("endpoint"), &endpoint));
    let owner = user.id;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut removed => break,
                () = events.closed() => break,
                () = tokio::time::sleep(HEARTBEAT) => {}
            }
            // Only a refusal closes the stream: the database may be away for a
            // moment, and no answer is delivered without this check anyway.
            let refused = still_permitted(&state, &token, owner)
                .await
                .is_err_and(|error| error.status.is_client_error());
            if refused || !events.try_send(": heartbeat\n\n".into()) {
                break;
            }
        }
        state.mcp.close(id);
    });
    Ok(response)
}

/// The project that a request names. Without one it is the system project.
async fn check_project(
    state: &ServerState,
    user: &CurrentUser,
    project_id: &str,
) -> Result<String, HttpError> {
    let project_id = match project_id.trim() {
        "" => DEFAULT_PROJECT_ID,
        other => other,
    };
    let grant = project::grant(state, user, project_id).await?;
    grant.require_active()?;
    grant.require(ProjectRole::Viewer)?;
    Ok(grant.project_id)
}

async fn receive(
    State(state): State<ServerState>,
    user: CurrentUser,
    request: Request,
) -> Result<Response, HttpError> {
    permit(&user)?;
    let query = validation::query(request.uri());
    let parameter = |name: &str| query[name].as_str().unwrap_or_default().to_owned();
    let requested = parameter("projectId");
    let session_id = Uuid::parse_str(&parameter("sessionId")).ok();
    let token = token_of(request.headers())?;
    let project_id = check_project(&state, &user, &requested).await?;
    let body = match Bytes::from_request(request, &state).await {
        Ok(body) => body,
        Err(rejection) => return Ok(rejection.into_response()),
    };

    let Some(response) = handle(&state, &body, &project_id).await else {
        // A notification has no answer.
        return Ok(StatusCode::ACCEPTED.into_response());
    };
    // A tool can run for minutes. The right to its result may be gone by then.
    still_permitted(&state, &token, user.id).await?;
    check_project(&state, &user, &project_id).await?;
    if let Some(id) = session_id
        && let Some((events, stream_token)) = state.mcp.find(id, user.id)
    {
        let delivered = still_permitted(&state, &stream_token, user.id)
            .await
            .is_ok()
            && events.try_send(event(Some("message"), &response.to_string()));
        if !delivered {
            state.mcp.close(id);
        }
    }
    Ok(ok(response).into_response())
}

/// A JSON-RPC error.
struct Fault {
    code: i64,
    message: String,
}

fn fault(code: i64, message: impl Into<String>) -> Fault {
    Fault {
        code,
        message: message.into(),
    }
}

/// Keeps the cause of a server error out of the answer; it is in the log.
impl From<HttpError> for Fault {
    fn from(error: HttpError) -> Self {
        fault(INTERNAL_ERROR, error.message)
    }
}

impl From<llm::LlmError> for Fault {
    fn from(error: llm::LlmError) -> Self {
        fault(INTERNAL_ERROR, error.to_string())
    }
}

fn reply(id: &Value, outcome: Result<Value, Fault>) -> Value {
    match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(Fault { code, message }) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        }),
    }
}

/// The answer to one message, or `None` for a notification.
async fn handle(state: &ServerState, body: &[u8], project_id: &str) -> Option<Value> {
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return Some(reply(&Value::Null, Err(fault(PARSE_ERROR, "Parse error"))));
    };
    let id = request.get("id");
    let Some(method) = request["method"].as_str() else {
        let invalid = fault(INVALID_REQUEST, "Invalid JSON-RPC request");
        return Some(reply(id.unwrap_or(&Value::Null), Err(invalid)));
    };
    let id = id?;
    let outcome = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "veriqorn-platform", "version": "1.0.0"}
        })),
        "initialized" | "notifications/initialized" | "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => call(state, &request["params"], project_id)
            .await
            .map(|text| json!({"content": [{"type": "text", "text": text}]})),
        other => Err(fault(
            METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        )),
    };
    Some(reply(id, outcome))
}

fn tools() -> Value {
    let text = |description: &str| json!({"type": "string", "description": description});
    json!([
        {
            "name": "search_code",
            "description": "Search the indexed codebase semantically. Returns relevant code snippets with file paths and relevance scores.",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": text("The search query"),
                    "topK": {"type": "number", "description": "Number of results to return (default 10)"},
                    "filePathPrefixes": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Filter results to files matching these path prefixes"
                    }
                }
            }
        },
        {
            "name": "ask_about_code",
            "description": "Ask a question about the codebase. Uses indexed retrieval and the configured LLM to generate an answer.",
            "inputSchema": {
                "type": "object",
                "required": ["question"],
                "properties": {"question": text("The question about the code")}
            }
        },
        {
            "name": "get_file_context",
            "description": "Get indexed code context for a specific file or symbol.",
            "inputSchema": {
                "type": "object",
                "required": ["filePath"],
                "properties": {"filePath": {"type": "string"}, "symbol": {"type": "string"}}
            }
        },
        {
            "name": "list_indexed_files",
            "description": "List all indexed files, optionally filtered by a path prefix.",
            "inputSchema": {"type": "object", "properties": {"prefix": {"type": "string"}}}
        }
    ])
}

fn required<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, Fault> {
    arguments[name]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| fault(INVALID_PARAMS, format!("{name} is required")))
}

/// Runs a tool and returns its text.
async fn call(state: &ServerState, params: &Value, project_id: &str) -> Result<String, Fault> {
    let name = params["name"].as_str().unwrap_or_default();
    let arguments = &params["arguments"];
    match name {
        "search_code" => search_code(state, arguments, project_id).await,
        "ask_about_code" => ask_about_code(state, arguments, project_id).await,
        "get_file_context" => get_file_context(state, arguments, project_id).await,
        "list_indexed_files" => list_indexed_files(state, arguments, project_id).await,
        other => Err(fault(INVALID_PARAMS, format!("Unknown tool: {other}"))),
    }
}

/// The places in the sources of the project that the search of the AI features
/// finds. The caller has checked the access to the project.
async fn find(state: &ServerState, project_id: &str, query: Query) -> Result<Vec<Evidence>, Fault> {
    let _permit = state
        .mcp
        .searches
        .acquire()
        .await
        .map_err(HttpError::internal)?;
    Ok(search::search(state, project_id, query).await?.items)
}

async fn search_code(
    state: &ServerState,
    arguments: &Value,
    project_id: &str,
) -> Result<String, Fault> {
    let query = Query {
        text: required(arguments, "query")?.to_owned(),
        // JavaScript cuts a fraction off.
        top_k: arguments["topK"].as_f64().map(|top| top.max(1.0) as usize),
        path_prefixes: arguments["filePathPrefixes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|prefix| prefix.as_str().map(str::to_owned))
            .collect(),
        ..Query::default()
    };
    let items = find(state, project_id, query).await?;
    if items.is_empty() {
        return Ok(
            "No results found. Run POST /api/v1/ai/index-jobs first to index a repository.".into(),
        );
    }
    let blocks: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            format!(
                "[{}] {} (relevance: {}%)\n{}",
                position + 1,
                item.path,
                (item.relevance * 100.0).round(),
                item.snippet
            )
        })
        .collect();
    Ok(blocks.join("\n\n---\n\n"))
}

async fn ask_about_code(
    state: &ServerState,
    arguments: &Value,
    project_id: &str,
) -> Result<String, Fault> {
    let question = required(arguments, "question")?;
    let query = Query {
        text: question.to_owned(),
        ..Query::default()
    };
    let items = find(state, project_id, query).await?;
    if items.is_empty() {
        return Ok(
            "No indexed context is available. Run an index job before asking code questions."
                .into(),
        );
    }
    let blocks: Vec<_> = items
        .iter()
        .map(|item| format!("### {}\n```\n{}\n```", item.path, item.snippet))
        .collect();
    let system = format!(
        "You are a code assistant. Use the following code context to answer accurately and cite file paths.\n\n{}",
        blocks.join("\n\n")
    );
    let messages = [
        llm::Message {
            role: "system",
            content: system,
        },
        llm::Message {
            role: "user",
            content: question.to_owned(),
        },
    ];
    let config = llm::load_config(state)
        .await?
        .ok_or_else(|| fault(INTERNAL_ERROR, "LLM is not configured"))?;
    Ok(llm::complete(state, &config, &messages, llm::ANSWER_TOKENS).await?)
}

async fn get_file_context(
    state: &ServerState,
    arguments: &Value,
    project_id: &str,
) -> Result<String, Fault> {
    let file_path = required(arguments, "filePath")?;
    let symbol = arguments["symbol"].as_str().filter(|s| !s.is_empty());
    let query = Query {
        text: symbol.unwrap_or(file_path).to_owned(),
        top_k: Some(20),
        path_hints: vec![file_path.to_owned()],
        symbol_hints: symbol.map(str::to_owned).into_iter().collect(),
        ..Query::default()
    };
    let mut items = find(state, project_id, query).await?;
    let matches = |item: &Evidence| item.path.contains(file_path) || file_path.contains(&item.path);
    if items.iter().any(matches) {
        items.retain(matches);
    } else {
        items.truncate(5);
    }
    if items.is_empty() {
        return Ok(format!("No indexed content found for {file_path}"));
    }
    let blocks: Vec<_> = items
        .iter()
        .map(|item| {
            format!(
                "### {} (chunk {})\n```\n{}\n```",
                item.path, item.chunk_index, item.snippet
            )
        })
        .collect();
    Ok(blocks.join("\n\n"))
}

async fn list_indexed_files(
    state: &ServerState,
    arguments: &Value,
    project_id: &str,
) -> Result<String, Fault> {
    let _permit = state
        .mcp
        .searches
        .acquire()
        .await
        .map_err(HttpError::internal)?;
    let catalog = catalog::present(state, project_id).await?;
    let Some(catalog) = catalog.filter(|catalog| !catalog.files.is_empty()) else {
        return Ok("No index catalog found. Run POST /api/v1/ai/index-jobs first.".into());
    };
    let prefix = arguments["prefix"].as_str().unwrap_or_default();
    let mut files = catalog.paths();
    files.retain(|file| file.contains(prefix));
    if files.is_empty() {
        return Ok("No indexed files matched the filter.".into());
    }
    Ok(format!(
        "Indexed files ({}):\n{}",
        files.len(),
        files.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        index_tokens::tokenize,
        server::{
            ai::testing::{AiServer, Directory},
            testing::{FakeLlm, TestServer, next_event},
        },
    };
    use axum::body::Body;

    async fn open(server: &TestServer, token: &str) -> (Body, String) {
        let response = server.send("GET", STREAM, token, Value::Null).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let endpoint = next_event(&mut body).await.unwrap();
        let path = endpoint
            .strip_prefix("event: endpoint\ndata: ")
            .unwrap()
            .trim_end();
        assert!(
            path.starts_with("/api/v1/mcp/messages?sessionId="),
            "{path}"
        );
        (body, path.to_owned())
    }

    fn request(method: &str, params: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    }

    fn tool(name: &str, arguments: Value) -> Value {
        request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    /// The JSON-RPC response of a message.
    async fn rpc(server: &TestServer, token: &str, path: &str, message: Value) -> Value {
        server.data("POST", path, token, message).await
    }

    async fn text(server: &TestServer, token: &str, path: &str, message: Value) -> String {
        let response = rpc(server, token, path, message).await;
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{response}"))
            .to_owned()
    }

    async fn store_catalog(server: &TestServer, key: &str, files: &[(&str, &str)]) {
        let chunks: Vec<_> = files
            .iter()
            .map(|(path, content)| {
                json!({"filePath": path, "content": content, "chunkIndex": 0, "tokens": tokenize(content)})
            })
            .collect();
        let catalog = json!({
            "generatedAt": "2026-01-02T03:04:05.000Z", "repositoryIds": ["app"], "chunks": chunks
        });
        // An index counts only with its repository.
        let repositories = json!([{"id": "app", "url": "https://git.example.test/app"}]);
        let setting = key.replace("aiAnalysisIndexCatalogFull", "aiAnalysisRepositories");
        for (key, value) in [(key, catalog), (&setting, repositories)] {
            server
                .database
                .db()
                .await
                .execute(
                    "INSERT INTO public.settings (key, value) VALUES ($1, $2)",
                    &[&key, &value.to_string()],
                )
                .await
                .unwrap();
        }
    }

    /// A project with its own catalog, and a user who may view it.
    async fn project_with_member(server: &TestServer, admin: &str) -> (String, i64, String) {
        let body = json!({"name": "Synthetic"});
        let project = server.data("POST", "/api/v1/projects", admin, body).await;
        let project = project["id"].as_str().unwrap().to_owned();
        let (user_id, user) = server.user(admin, "user@example.test").await;
        let members = format!("/api/v1/projects/{project}/members");
        let body = json!({"userId": user_id, "projectRole": "viewer"});
        server.data("POST", &members, admin, body).await;
        let key = format!("aiAnalysisIndexCatalogFull:{project}");
        store_catalog(server, &key, &[("src/own.rs", "fn renew_session() {}")]).await;
        (project, user_id, user)
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn protocol_and_tools_on_the_default_project() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let files = [
            ("src/auth.rs", "fn renew_session() {}"),
            ("docs/a.md", "text"),
        ];
        store_catalog(&server, "aiAnalysisIndexCatalogFull", &files).await;

        let response = rpc(&server, &admin, MESSAGES, request("initialize", json!({}))).await;
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        let response = rpc(
            &server,
            &admin,
            OLD_MESSAGES,
            request("tools/list", json!({})),
        )
        .await;
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 4);

        let found = tool("search_code", json!({"query": "session"}));
        let found = text(&server, &admin, MESSAGES, found).await;
        assert!(
            found.starts_with("[1] src/auth.rs (relevance: 100%)\n"),
            "{found}"
        );
        let listed = tool("list_indexed_files", json!({"prefix": "src"}));
        let listed = text(&server, &admin, MESSAGES, listed).await;
        assert_eq!(listed, "Indexed files (1):\nsrc/auth.rs");
        let context = tool("get_file_context", json!({"filePath": "src/auth.rs"}));
        let context = text(&server, &admin, MESSAGES, context).await;
        assert!(
            context.starts_with("### src/auth.rs (chunk 0)"),
            "{context}"
        );
        let typo = tool("search_code", json!({"query": "renew_sesion"}));
        let typo = text(&server, &admin, MESSAGES, typo).await;
        assert!(typo.starts_with("[1] src/auth.rs"), "{typo}");

        for (message, code) in [
            (request("unknown", json!({})), METHOD_NOT_FOUND),
            (tool("unknown", json!({})), INVALID_PARAMS),
            (tool("search_code", json!({})), INVALID_PARAMS),
            (json!({"id": 1}), INVALID_REQUEST),
            (json!([]), INVALID_REQUEST),
        ] {
            let response = rpc(&server, &admin, MESSAGES, message.clone()).await;
            assert_eq!(response["error"]["code"], code, "{message}");
        }
        let large = tool("search_code", json!({"query": "a".repeat(1024 * 1024)}));
        assert_eq!(
            server.refusal("POST", MESSAGES, &admin, large).await,
            "413 PAYLOAD_TOO_LARGE"
        );
        let notification = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let (status, body) = server.call("POST", MESSAGES, &admin, notification).await;
        assert_eq!((status, body), (StatusCode::ACCEPTED, Value::Null));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_index_of_the_platform_is_not_searched_for_another_project() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (project, _, user) = project_with_member(&server, &admin).await;
        // As Bun built it for a project without repositories.
        let index = json!({
            "generatedAt": "2026-01-02T03:04:05.000Z",
            "repositoryIds": ["test-suite"],
            "chunks": [{
                "filePath": "test/platform.spec.ts", "content": "renew_session",
                "chunkIndex": 0, "tokens": tokenize("renew_session")
            }]
        });
        let built_in = json!([{"id": "test-suite", "localPath": "test", "sourceType": "local"}]);
        let key = format!("aiAnalysisIndexCatalogFull:{project}");
        let setting = format!("aiAnalysisRepositories:{project}");
        for (key, value) in [(&key, index), (&setting, built_in)] {
            server
                .database
                .db()
                .await
                .execute(
                    "UPDATE public.settings SET value = $2 WHERE key = $1",
                    &[key, &value.to_string()],
                )
                .await
                .unwrap();
        }
        let path = format!("{MESSAGES}?projectId={project}");
        let search = tool("search_code", json!({"query": "session"}));
        let own = format!("/api/v1/projects/{project}");
        for default in [false, true] {
            let change = json!({"isDefault": default});
            server.data("PATCH", &own, &admin, change).await;
            let found = text(&server, &user, &path, search.clone()).await;
            assert!(found.starts_with("No results found."), "{found}");
            let listed = tool("list_indexed_files", json!({}));
            let listed = text(&server, &user, &path, listed).await;
            assert!(listed.starts_with("No index catalog found."), "{listed}");
        }
        // The system project may mean the platform itself, whichever project
        // the web interface opens first.
        let copy = "INSERT INTO public.settings (key, value)
                    SELECT split_part(key, ':', 1), value FROM public.settings
                    WHERE key = ANY($1)";
        let db = server.database.db().await;
        db.execute(copy, &[&vec![&key, &setting]]).await.unwrap();
        let index = catalog::load(&server.state, "default").await.unwrap();
        assert_eq!(index.unwrap().paths(), ["test/platform.spec.ts"]);
        // This server does not have its sources, so nobody knows what is there.
        let found = text(&server, &admin, MESSAGES, search).await;
        assert!(found.starts_with("No results found."), "{found}");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn answers_go_to_the_stream_of_their_owner_only() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (_, user) = server.user(&admin, "user@example.test").await;
        let (mut events, path) = open(&server, &admin).await;

        // Another account names the session. It gets its answer, the stream none.
        let message = request("ping", json!({}));
        let session = path.split_once('?').unwrap().1;
        let project = json!({"name": "Synthetic"});
        let project = server
            .data("POST", "/api/v1/projects", &admin, project)
            .await;
        assert_eq!(
            server
                .refusal(
                    "POST",
                    &format!("{path}&projectId={}", project["id"].as_str().unwrap()),
                    &user,
                    message.clone()
                )
                .await,
            "403 PROJECT_FORBIDDEN"
        );
        let members = format!("/api/v1/projects/{}/members", DEFAULT_PROJECT_ID);
        let me = server.data("GET", "/api/v1/me", &user, Value::Null).await;
        let body = json!({"userId": me["id"], "projectRole": "viewer"});
        server.data("POST", &members, &admin, body).await;
        rpc(&server, &user, &format!("{MESSAGES}?{session}"), message).await;

        let own = json!({"jsonrpc": "2.0", "id": "mine", "method": "ping"});
        rpc(&server, &admin, &path, own).await;
        let event = next_event(&mut events).await.unwrap();
        assert!(event.starts_with("event: message\ndata: "), "{event}");
        assert!(event.contains(r#""id":"mine""#), "{event}");
    }

    /// A client of the protocol posts to the address that the stream names and adds
    /// nothing to it.
    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_stream_names_the_address_of_its_project() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (project, user_id, user) = project_with_member(&server, &admin).await;
        let files = [("src/system.rs", "fn renew_session() {}")];
        store_catalog(&server, "aiAnalysisIndexCatalogFull", &files).await;
        let list = tool("list_indexed_files", json!({}));
        for token in [&user, &admin] {
            for stream in [STREAM, OLD_STREAM] {
                let stream = format!("{stream}?projectId={project}");
                let response = server.send("GET", &stream, token, Value::Null).await;
                assert_eq!(response.status(), StatusCode::OK);
                let mut body = response.into_body();
                let endpoint = next_event(&mut body).await.unwrap();
                let path = endpoint.trim_end().rsplit_once("data: ").unwrap().1;
                let (status, _) = server.call("POST", path, token, list.clone()).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                let answer = next_event(&mut body).await.unwrap();
                assert!(answer.contains("src/own.rs"), "{answer}");
                assert!(!answer.contains("src/system.rs"), "{answer}");
            }
        }

        // Without an access there is no stream that could not be used.
        let refusal = async |stream: &str, token: &str| {
            let stream = format!("{STREAM}?projectId={stream}");
            server.refusal("GET", &stream, token, Value::Null).await
        };
        assert_eq!(refusal("missing", &user).await, "404 PROJECT_NOT_FOUND");
        assert_eq!(refusal("default", &user).await, "403 PROJECT_FORBIDDEN");
        let member = format!("/api/v1/projects/{project}/members/{user_id}");
        server.data("DELETE", &member, &admin, Value::Null).await;
        assert_eq!(refusal(&project, &user).await, "403 PROJECT_FORBIDDEN");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_repositories_of_the_project_are_searched_as_they_are_now() {
        let (own, other) = (Directory::new(), Directory::new());
        own.write("src/own.rs", "fn renew_session() {}\n");
        other.write("src/other.rs", "fn renew_session() {}\n");
        let ai = AiServer::start(&[], &[&own, &other]).await;
        let shop = ai.project("Shop").await;
        let blog = ai.project("Blog").await;
        ai.index(&shop, &[("app", &own)]).await;
        ai.index(&blog, &[("app", &other)]).await;
        let path = format!("{MESSAGES}?projectId={shop}");
        let search = async |query: &str| {
            let message = tool("search_code", json!({"query": query}));
            text(&ai.server, &ai.admin, &path, message).await
        };

        // A change counts before the next index job, and only in indexed files.
        own.write("src/own.rs", "fn close_session() {}\n");
        own.write("src/new.rs", "fn close_session() {}\n");
        other.write("src/other.rs", "fn close_session() {}\n");
        let found = search("close_session").await;
        assert!(
            found.starts_with("[1] src/own.rs (relevance: 100%)\n"),
            "{found}"
        );
        assert!(!found.contains("[2]"), "{found}");
        // What is no line any more is left to the search in the index.
        let found = search("renew_session").await;
        assert!(
            found.contains("src/own.rs") && !found.contains("other"),
            "{found}"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn every_call_checks_the_current_rights() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (project, user_id, user) = project_with_member(&server, &admin).await;
        let path = format!("{MESSAGES}?projectId={project}");
        let search = tool("search_code", json!({"query": "session"}));
        let found = text(&server, &user, &path, search.clone()).await;
        assert!(found.contains("src/own.rs"), "{found}");

        let refusal = |path: String, token: String| {
            let search = search.clone();
            let server = &server;
            async move { server.refusal("POST", &path, &token, search).await }
        };
        let missing = format!("{MESSAGES}?projectId=missing");
        assert_eq!(
            refusal(missing, user.clone()).await,
            "404 PROJECT_NOT_FOUND"
        );
        let member = format!("/api/v1/projects/{project}/members/{user_id}");
        server.data("DELETE", &member, &admin, Value::Null).await;
        assert_eq!(
            refusal(path.clone(), user.clone()).await,
            "403 PROJECT_FORBIDDEN"
        );
        server
            .data(
                "DELETE",
                &format!("/api/v1/projects/{project}"),
                &admin,
                Value::Null,
            )
            .await;
        assert_eq!(
            refusal(path.clone(), admin.clone()).await,
            "400 PROJECT_ARCHIVED"
        );

        let account = format!("/api/v1/users/{user_id}");
        let demote = json!({"role": "kb_viewer"});
        server.data("PUT", &account, &admin, demote).await;
        let user = server
            .sign_in("user@example.test", "Synthetic-User-1")
            .await;
        assert_eq!(
            refusal(MESSAGES.into(), user.clone()).await,
            "403 MCP_FORBIDDEN"
        );
        assert_eq!(
            server.refusal("GET", STREAM, &user, Value::Null).await,
            "403 MCP_FORBIDDEN"
        );
        assert_eq!(
            server.refusal("GET", OLD_STREAM, "", Value::Null).await,
            "401 AUTH_REQUIRED"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_right_withdrawn_during_a_call_withholds_the_answer() {
        let llm = FakeLlm::start().await;
        let (server, admin) = llm.serve().await;
        let (project, user_id, user) = project_with_member(&server, &admin).await;
        let path = format!("{MESSAGES}?projectId={project}");
        let ask = tool("ask_about_code", json!({"question": "session?"}));
        let answer = json!({"choices": [{"message": {"content": "an answer"}}]});

        let allowed = async {
            let call = llm.accept().await;
            let system = call.body["messages"][0]["content"].as_str().unwrap();
            assert!(system.contains("### src/own.rs"), "{system}");
            call.reply(200, answer.clone()).await;
        };
        let (found, ()) = tokio::join!(text(&server, &user, &path, ask.clone()), allowed);
        assert_eq!(found, "an answer");

        let withdrawn = async {
            let call = llm.accept().await;
            let member = format!("/api/v1/projects/{project}/members/{user_id}");
            server.data("DELETE", &member, &admin, Value::Null).await;
            call.reply(200, answer.clone()).await;
        };
        let (refused, ()) = tokio::join!(server.refusal("POST", &path, &user, ask), withdrawn);
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_stream_closes_with_its_session_and_on_the_next_one_too_many() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let first_token = server
            .sign_in("admin@example.test", "Synthetic-Admin-1")
            .await;
        let (mut first, path) = open(&server, &first_token).await;

        // Signing out ends all sessions. A new sign-in must not feed the old stream.
        server
            .data("DELETE", "/api/v1/auth/session", &admin, Value::Null)
            .await;
        let admin = server.admin().await;
        rpc(&server, &admin, &path, request("ping", json!({}))).await;
        assert_eq!(next_event(&mut first).await, None);

        let (mut oldest, _) = open(&server, &admin).await;
        let mut others = Vec::new();
        for _ in 0..SESSIONS_PER_USER {
            others.push(open(&server, &admin).await);
        }
        assert_eq!(next_event(&mut oldest).await, None);
    }
}
