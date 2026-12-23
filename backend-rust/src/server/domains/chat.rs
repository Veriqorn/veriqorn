//! Conversations of a user with the configured language model. Only the owner
//! sees a conversation; to everyone else, administrators too, it does not exist.

use crate::{
    chat::{self, MAX_MESSAGES, MAX_TEXT, Operation},
    server::{
        auth::{
            CurrentUser,
            project::{self, ProjectRole},
            session,
        },
        domains::ai_kb::context::Articles,
        error::HttpError,
        http::{
            JsonBody, Reply, cookies, no_content, ok,
            sse::{EventSender, event_stream},
        },
        llm,
        routes::Routes,
        state::ServerState,
        timestamps,
        validation::{check, row_id},
    },
};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, Method},
    response::Response,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_postgres::Transaction;

const CONVERSATIONS: &str = "/api/v1/chat/conversations";
const CONVERSATION: &str = "/api/v1/chat/conversations/{id}";
const TITLE: &str = "/api/v1/chat/conversations/{id}/title";
const MESSAGES: &str = "/api/v1/chat/conversations/{id}/messages";
const STREAMS: &str = "/api/v1/chat/conversations/{id}/message-streams";
const MESSAGE: &str = "/api/v1/chat/messages/{messageId}";

const OLD_CONVERSATIONS: &str = "/chat/conversations";
const OLD_CONVERSATION: &str = "/chat/conversations/{id}";
const OLD_MESSAGES: &str = "/chat/conversations/{id}/messages";
const OLD_STREAMS: &str = "/chat/conversations/{id}/messages/stream";

const TIMESTAMPS: &[&str] = &["createdAt", "updatedAt"];
/// The messages that the model gets, the new one included.
const HISTORY: i64 = 20;
/// The length of one message, in characters.
const MAX_CONTENT: usize = 100_000;
/// How often a running answer checks that its session is still valid.
const SESSION_CHECK: Duration = Duration::from_secs(5);

const INSTRUCTION: &str = "You are an engineering assistant helping review test failures and code. Answer concisely; show small code snippets only when they help.";

pub fn routes() -> Routes {
    Routes::default()
        .get(CONVERSATIONS, list)
        .post(CONVERSATIONS, create)
        .get(CONVERSATION, read)
        .delete(CONVERSATION, delete)
        .put(TITLE, rename)
        .get(MESSAGES, messages)
        .post(MESSAGES, add_message)
        .post(STREAMS, stream_message)
        .delete(MESSAGE, delete_message)
        .legacy(Method::GET, OLD_CONVERSATIONS, CONVERSATIONS, list)
        .legacy(Method::POST, OLD_CONVERSATIONS, CONVERSATIONS, create)
        .legacy(Method::GET, OLD_CONVERSATION, CONVERSATION, read)
        .legacy(Method::DELETE, OLD_CONVERSATION, CONVERSATION, delete)
        .legacy(Method::GET, OLD_MESSAGES, MESSAGES, messages)
        .legacy(Method::POST, OLD_MESSAGES, MESSAGES, add_message)
        .legacy(Method::POST, OLD_STREAMS, STREAMS, stream_message)
}

fn invalid(message: &'static str) -> HttpError {
    HttpError::bad_request("CHAT_VALIDATION", message)
}

fn conversation_not_found() -> HttpError {
    HttpError::not_found("CONVERSATION_NOT_FOUND", "Conversation not found")
}

fn message_not_found() -> HttpError {
    HttpError::not_found("MESSAGE_NOT_FOUND", "Message not found")
}

fn conversation_id(value: &str) -> Result<i32, HttpError> {
    row_id(
        value,
        || invalid("Invalid conversation id"),
        conversation_not_found,
    )
}

/// A body that may be missing or broken reads as an empty object, as in Bun.
fn lenient(body: &Bytes) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|_| json!({}))
}

/// PostgreSQL text cannot hold NUL.
fn refuse_nul(value: &str) -> Result<(), HttpError> {
    if value.contains('\0') {
        Err(invalid("Text must not contain null characters"))
    } else {
        Ok(())
    }
}

fn check_content(content: &str) -> Result<(), HttpError> {
    refuse_nul(content)?;
    if content.chars().count() > MAX_CONTENT {
        return Err(invalid("content must have at most 100000 characters"));
    }
    Ok(())
}

/// Adds a message of the client in a transaction that is not committed yet. The
/// answer to it may go beyond the limit, so that no question stays without one.
async fn add(
    transaction: &Transaction<'_>,
    user: &CurrentUser,
    conversation: i32,
    role: &str,
    content: &str,
) -> Result<Value, HttpError> {
    let message = Operation::AddMessage {
        conversation,
        role: Some(role),
        content: Some(content),
    };
    // This also locks the conversation, so nobody else adds to it meanwhile.
    let added = chat::run(transaction, user.id, message)
        .await?
        .ok_or_else(conversation_not_found)?;
    let row = transaction
        .query_one(
            r#"SELECT count(*), sum(octet_length(content))::int8
               FROM public.chat_message WHERE "conversationId" = $1"#,
            &[&conversation],
        )
        .await?;
    if row.get::<_, i64>(0) > MAX_MESSAGES || row.get::<_, i64>(1) > MAX_TEXT {
        return Err(HttpError::conflict(
            "CONVERSATION_FULL",
            "The conversation is full. Start a new one",
        ));
    }
    Ok(added)
}

/// Repeats the sign-in check in the transaction of a write: the account cannot
/// be deleted before the transaction ends.
async fn confirm_account(
    transaction: &Transaction<'_>,
    user: &CurrentUser,
) -> Result<(), HttpError> {
    transaction
        .query_opt(
            r#"SELECT 1 FROM public."user" WHERE id = $1 FOR SHARE"#,
            &[&user.id],
        )
        .await?
        .map(drop)
        .ok_or_else(|| HttpError::unauthorized("AUTH_INVALID", "Authentication failed"))
}

async fn query(
    state: &ServerState,
    user: &CurrentUser,
    operation: Operation<'_>,
) -> Result<Value, HttpError> {
    let value = chat::run(&**state.db().await?, user.id, operation)
        .await?
        .ok_or_else(conversation_not_found)?;
    Ok(timestamps::publish(value, TIMESTAMPS))
}

/// Runs a change in a transaction that checks the account again.
async fn change(
    state: &ServerState,
    user: &CurrentUser,
    operation: Operation<'_>,
) -> Result<Value, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_account(&transaction, user).await?;
    let value = chat::run(&*transaction, user.id, operation)
        .await?
        .ok_or_else(conversation_not_found)?;
    transaction.commit().await?;
    Ok(timestamps::publish(value, TIMESTAMPS))
}

async fn list(State(state): State<ServerState>, user: CurrentUser) -> Result<Reply, HttpError> {
    Ok(ok(query(&state, &user, Operation::List).await?))
}

async fn create(
    State(state): State<ServerState>,
    user: CurrentUser,
    body: Bytes,
) -> Result<Reply, HttpError> {
    let project = match &lenient(&body)["projectId"] {
        Value::Number(number) => Some(
            number
                .as_i64()
                .and_then(|number| i32::try_from(number).ok())
                .ok_or_else(|| invalid("projectId must be an integer"))?,
        ),
        _ => None,
    };
    Ok(ok(change(&state, &user, Operation::Create(project)).await?))
}

async fn read(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Reply, HttpError> {
    let id = conversation_id(&id)?;
    Ok(ok(query(&state, &user, Operation::Get(id)).await?))
}

async fn messages(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Reply, HttpError> {
    let id = conversation_id(&id)?;
    Ok(ok(query(&state, &user, Operation::Messages(id)).await?))
}

async fn delete(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, HttpError> {
    let id = conversation_id(&id)?;
    change(&state, &user, Operation::Delete(id)).await?;
    Ok(no_content())
}

async fn rename(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let id = conversation_id(&id)?;
    let title = body["title"]
        .as_str()
        .ok_or_else(|| invalid("title is required"))?;
    refuse_nul(title)?;
    if title.chars().count() > 255 {
        return Err(invalid("title must have at most 255 characters"));
    }
    let renamed = change(&state, &user, Operation::Title(id, Some(title))).await?;
    Ok(ok(renamed))
}

async fn add_message(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let conversation = conversation_id(&id)?;
    let content = body["content"]
        .as_str()
        .ok_or_else(|| invalid("content is required"))?;
    let role = body["role"].as_str().unwrap_or("user");
    check_content(content)?;
    refuse_nul(role)?;
    if role.chars().count() > 20 {
        return Err(invalid("role must have at most 20 characters"));
    }
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_account(&transaction, &user).await?;
    let message = add(&transaction, &user, conversation, role, content).await?;
    transaction.commit().await?;
    Ok(ok(timestamps::publish(message, TIMESTAMPS)))
}

async fn delete_message(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Response, HttpError> {
    let id = row_id(&id, || invalid("Invalid message id"), message_not_found)?;
    let outcome = change(&state, &user, Operation::DeleteMessage(id)).await?;
    // A message of another user is answered like a message that does not exist.
    if outcome["deleted"] == true {
        Ok(no_content())
    } else {
        Err(message_not_found())
    }
}

/// Saves the question, then streams the answer as server-sent events:
/// `chunk` for each piece, then `done` with the saved message, or `error`.
///
/// With the `projectId` of a project, as on the knowledge base site, the answer
/// comes from the articles of that project. Without one, the model gets the
/// conversation alone.
async fn stream_message(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, HttpError> {
    let body = lenient(&body);
    let content = check(&body, "CHAT_VALIDATION", "content is required", |fields| {
        fields.text("content").required()
    })?;
    if content.trim().is_empty() {
        return Err(invalid("content is required"));
    }
    check_content(&content)?;
    let conversation = conversation_id(&id)?;
    let token = cookies::read_token(&headers)
        .ok_or_else(|| HttpError::unauthorized("AUTH_REQUIRED", "Authentication is required"))?;
    // Checked before the question is stored: a refused one leaves no trace.
    let articles = match body["projectId"].as_str() {
        Some(project) => {
            let grant = project::grant(&state, &user, project).await?;
            grant.require_active()?;
            grant.require(ProjectRole::Viewer)?;
            Some(Articles::read(&state, &grant.project_id).await?)
        }
        None => None,
    };
    let history = ask(&state, &user, conversation, &content, articles.as_ref()).await?;

    let (events, response) = event_stream();
    let turn = Turn {
        state,
        user,
        token: token.to_owned(),
        conversation,
    };
    tokio::spawn(async move {
        tokio::select! {
            () = events.closed() => {}
            () = answer(&turn, history, &events) => {}
        }
    });
    Ok(response)
}

/// Stores the question and returns what the model gets.
async fn ask(
    state: &ServerState,
    user: &CurrentUser,
    conversation: i32,
    content: &str,
    articles: Option<&Articles>,
) -> Result<Vec<llm::Message>, HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_account(&transaction, user).await?;
    add(&transaction, user, conversation, "user", content).await?;
    let rows = transaction
        .query(
            r#"
        SELECT role, content FROM public.chat_message
        WHERE "conversationId" = $1 ORDER BY "createdAt" DESC, id DESC LIMIT $2
    "#,
            &[&conversation, &HISTORY],
        )
        .await?;
    transaction.commit().await?;
    let history = rows.iter().rev().map(|row| llm::Message {
        role: match row.get::<_, &str>(0) {
            "assistant" => "assistant",
            "system" => "system",
            _ => "user",
        },
        content: row.get(1),
    });
    Ok(match articles {
        Some(articles) => articles.prompt(history.collect()),
        None => {
            let instruction = llm::Message {
                role: "system",
                content: INSTRUCTION.into(),
            };
            std::iter::once(instruction).chain(history).collect()
        }
    })
}

/// Who asked, and where.
struct Turn {
    state: ServerState,
    user: CurrentUser,
    token: String,
    conversation: i32,
}

impl Turn {
    async fn signed_in(&self) -> Result<(), HttpError> {
        let user = session::authenticate(&self.state, &self.token).await?;
        if user.id == self.user.id {
            Ok(())
        } else {
            Err(HttpError::unauthorized(
                "AUTH_INVALID",
                "Authentication failed",
            ))
        }
    }

    /// Saves the answer if the session still holds and the conversation exists.
    async fn save(&self, content: &str) -> Result<Value, HttpError> {
        self.signed_in().await?;
        let message = Operation::AddMessage {
            conversation: self.conversation,
            role: Some("assistant"),
            content: Some(content),
        };
        change(&self.state, &self.user, message).await
    }
}

async fn answer(turn: &Turn, history: Vec<llm::Message>, events: &EventSender) {
    let message = match generate(turn, &history, events).await {
        Ok(content) => turn
            .save(&content.replace('\0', ""))
            .await
            .map_err(|error| error.message.into_owned()),
        Err(message) => Err(message),
    };
    let last = match message {
        Ok(message) => json!({"type": "done", "message": message}),
        Err(message) => json!({"type": "error", "message": message}),
    };
    events.data(&last).await;
}

/// Passes the pieces on and returns the whole answer, or why there is none.
async fn generate(
    turn: &Turn,
    history: &[llm::Message],
    events: &EventSender,
) -> Result<String, String> {
    let state = &turn.state;
    let config = llm::load_config(state)
        .await
        .map_err(|error| error.message.into_owned())?
        .ok_or("LLM is not configured")?;
    let mut answer = llm::stream(state, &config, history, llm::ANSWER_TOKENS)
        .await
        .map_err(|error| error.to_string())?;
    let mut content = String::new();
    let mut checked = tokio::time::Instant::now();
    while let Some(piece) = answer.next().await.map_err(|error| error.to_string())? {
        if checked.elapsed() >= SESSION_CHECK {
            turn.signed_in()
                .await
                .map_err(|error| error.message.into_owned())?;
            checked = tokio::time::Instant::now();
        }
        content.push_str(&piece);
        if !events
            .data(&json!({"type": "chunk", "content": piece}))
            .await
        {
            return Err("The client is gone".into());
        }
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use crate::server::testing::{FakeLlm, TestServer, next_event};
    use axum::{body::Body, http::StatusCode};
    use serde_json::{Value, json};

    const CONVERSATIONS: &str = "/api/v1/chat/conversations";

    async fn conversation(server: &TestServer, token: &str) -> String {
        let created = server.data("POST", CONVERSATIONS, token, Value::Null).await;
        format!("{CONVERSATIONS}/{}", created["id"])
    }

    async fn contents(server: &TestServer, token: &str, path: &str) -> Vec<String> {
        let path = format!("{path}/messages");
        let messages = server.data("GET", &path, token, Value::Null).await;
        messages
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                format!(
                    "{} {}",
                    m["role"].as_str().unwrap(),
                    m["content"].as_str().unwrap()
                )
            })
            .collect()
    }

    fn data(event: Option<String>) -> Value {
        let event = event.expect("the stream ended");
        serde_json::from_str(event.strip_prefix("data: ").unwrap()).unwrap()
    }

    async fn ask(server: &TestServer, token: &str, path: &str, content: &str) -> Body {
        let path = format!("{path}/message-streams");
        let body = json!({"content": content});
        let response = server.send("POST", &path, token, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        response.into_body()
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn conversations_belong_to_their_owner() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (user_id, user) = server.user(&admin, "user@example.test").await;

        let created = server
            .data("POST", CONVERSATIONS, &user, json!({"projectId": 7}))
            .await;
        assert_eq!(created["title"], "New Chat");
        assert_eq!(created["userId"], user_id);
        assert_eq!(created["projectId"], 7);
        assert!(created["createdAt"].as_str().unwrap().ends_with('Z'));
        let path = format!("{CONVERSATIONS}/{}", created["id"]);
        let messages = format!("{path}/messages");
        let message = server
            .data("POST", &messages, &user, json!({"content": "hello"}))
            .await;
        assert_eq!(message["role"], "user");
        let title = format!("{path}/title");
        let renamed = server
            .data("PUT", &title, &user, json!({"title": "Renamed"}))
            .await;
        assert_eq!(renamed["title"], "Renamed");

        let read = server.data("GET", &path, &user, Value::Null).await;
        assert_eq!(read["messages"][0]["content"], "hello");
        let listed = server.data("GET", CONVERSATIONS, &user, Value::Null).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);
        let listed = server
            .data("GET", "/chat/conversations", &user, Value::Null)
            .await;
        assert_eq!(listed[0]["id"], created["id"]);

        // An administrator has no access to the conversation of somebody else.
        let others = server.data("GET", CONVERSATIONS, &admin, Value::Null).await;
        assert_eq!(others, json!([]));
        let message_path = format!("/api/v1/chat/messages/{}", message["id"]);
        let stream = format!("{path}/message-streams");
        for (method, path, body) in [
            ("GET", &path, Value::Null),
            ("DELETE", &path, Value::Null),
            ("GET", &messages, Value::Null),
            ("POST", &messages, json!({"content": "x"})),
            ("PUT", &title, json!({"title": "x"})),
            ("POST", &stream, json!({"content": "x"})),
        ] {
            assert_eq!(
                server.refusal(method, path, &admin, body).await,
                "404 CONVERSATION_NOT_FOUND",
                "{method} {path}"
            );
        }
        for path in [message_path.as_str(), "/api/v1/chat/messages/999999"] {
            assert_eq!(
                server.refusal("DELETE", path, &admin, Value::Null).await,
                "404 MESSAGE_NOT_FOUND"
            );
        }
        assert_eq!(contents(&server, &user, &path).await, ["user hello"]);

        for (method, path, body) in [
            ("GET", format!("{CONVERSATIONS}/x"), Value::Null),
            ("POST", messages.clone(), json!({})),
            (
                "POST",
                messages.clone(),
                json!({"content": "x", "role": "r".repeat(21)}),
            ),
            ("POST", messages.clone(), json!({"content": "\u{0}"})),
            ("PUT", title.clone(), json!({"title": "t".repeat(256)})),
            ("POST", stream.clone(), json!({"content": "  "})),
            ("POST", CONVERSATIONS.into(), json!({"projectId": 1.5})),
        ] {
            assert_eq!(
                server.refusal(method, &path, &user, body).await,
                "400 CHAT_VALIDATION",
                "{method} {path}"
            );
        }
        assert_eq!(
            server.refusal("GET", CONVERSATIONS, "", Value::Null).await,
            "401 AUTH_REQUIRED"
        );

        for path in [&message_path, &path] {
            let (status, _) = server.call("DELETE", path, &user, Value::Null).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        assert_eq!(
            server.refusal("GET", &path, &user, Value::Null).await,
            "404 CONVERSATION_NOT_FOUND"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_answer_is_streamed_and_saved() {
        let llm = FakeLlm::start().await;
        let (server, admin) = llm.serve().await;
        let path = conversation(&server, &admin).await;
        for number in 0..25 {
            let body = json!({"content": format!("old {number}")});
            server
                .data("POST", &format!("{path}/messages"), &admin, body)
                .await;
        }

        let mut events = ask(&server, &admin, &path, "new question").await;
        let mut call = llm.accept().await;
        let sent = call.body["messages"].as_array().unwrap().clone();
        assert_eq!(call.body["stream"], true);
        assert_eq!(sent.len(), 21);
        assert_eq!(sent[0]["role"], "system");
        // The newest messages, not the oldest.
        assert_eq!(sent[1]["content"], "old 6");
        assert_eq!(sent[20]["content"], "new question");

        call.start_events().await;
        call.piece("Hel").await;
        assert_eq!(
            data(next_event(&mut events).await),
            json!({"type": "chunk", "content": "Hel"})
        );
        call.piece("lo").await;
        assert_eq!(data(next_event(&mut events).await)["content"], "lo");
        call.done().await;
        let done = data(next_event(&mut events).await);
        assert_eq!(done["type"], "done");
        assert_eq!(done["message"]["content"], "Hello");
        assert_eq!(done["message"]["role"], "assistant");
        assert_eq!(next_event(&mut events).await, None);
        let saved = contents(&server, &admin, &path).await;
        assert_eq!(saved[25..], ["user new question", "assistant Hello"]);

        // A provider that does not stream, on the old path.
        let old = format!("{}/messages/stream", path.strip_prefix("/api/v1").unwrap());
        let response = server
            .send("POST", &old, &admin, json!({"content": "again"}))
            .await;
        assert_eq!(response.headers()["deprecation"], "true");
        let mut events = response.into_body();
        let reply = json!({"choices": [{"message": {"content": "whole"}}]});
        llm.accept().await.reply(200, reply).await;
        assert_eq!(data(next_event(&mut events).await)["content"], "whole");
        assert_eq!(data(next_event(&mut events).await)["type"], "done");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_conversation_has_an_end() {
        let llm = FakeLlm::start().await;
        let (server, admin) = llm.serve().await;
        let fill = async |path: &str, count: i32, length: i32| {
            let id: i32 = path.rsplit('/').next().unwrap().parse().unwrap();
            let sql = r#"INSERT INTO public.chat_message ("conversationId", role, content)
                         SELECT $1, 'user', rpad(number || ' ', $3, 'x')
                         FROM generate_series(1, $2) AS number"#;
            let db = server.database.db().await;
            db.execute(sql, &[&id, &count, &length]).await.unwrap();
        };
        let first = |contents: &[String]| contents[0].split(' ').nth(1).unwrap().to_owned();
        let question = json!({"content": "one more"});

        // The newest messages of a conversation that Bun let grow.
        let long = conversation(&server, &admin).await;
        fill(&long, 1500, 10).await;
        let read = contents(&server, &admin, &long).await;
        assert_eq!((read.len(), first(&read).as_str()), (1000, "501"));
        let whole = server.data("GET", &long, &admin, Value::Null).await;
        assert_eq!(whole["messages"].as_array().unwrap().len(), 1000);
        let large = conversation(&server, &admin).await;
        fill(&large, 50, 1024 * 1024).await;
        let read = contents(&server, &admin, &large).await;
        assert_eq!((read.len(), first(&read).as_str()), (4, "47"));
        for path in [&long, &large] {
            for route in ["messages", "message-streams"] {
                let path = format!("{path}/{route}");
                let refused = server
                    .refusal("POST", &path, &admin, question.clone())
                    .await;
                assert_eq!(refused, "409 CONVERSATION_FULL");
            }
        }
        assert_eq!(contents(&server, &admin, &large).await, read);

        // The answer to the last question still has a place.
        let path = conversation(&server, &admin).await;
        fill(&path, 999, 10).await;
        let mut events = ask(&server, &admin, &path, "the last one").await;
        let reply = json!({"choices": [{"message": {"content": "whole"}}]});
        llm.accept().await.reply(200, reply).await;
        assert_eq!(data(next_event(&mut events).await)["content"], "whole");
        assert_eq!(data(next_event(&mut events).await)["type"], "done");
        let read = contents(&server, &admin, &path).await;
        assert_eq!(read[998..], ["user the last one", "assistant whole"]);

        let path = format!("{}/messages", conversation(&server, &admin).await);
        for (length, expected) in [(100_000, None), (100_001, Some("400 CHAT_VALIDATION"))] {
            let body = json!({"content": "ж".repeat(length)});
            match expected {
                None => drop(server.data("POST", &path, &admin, body).await),
                Some(code) => assert_eq!(server.refusal("POST", &path, &admin, body).await, code),
            }
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_failed_answer_is_not_saved_and_hides_the_provider() {
        let llm = FakeLlm::start().await;
        let (server, admin) = llm.serve().await;
        let path = conversation(&server, &admin).await;

        let mut events = ask(&server, &admin, &path, "one").await;
        let secret = json!({"error": "Incorrect key synthetic-key"});
        llm.accept().await.reply(401, secret).await;
        assert_eq!(
            data(next_event(&mut events).await),
            json!({"type": "error", "message": "LLM API error 401"})
        );
        assert_eq!(next_event(&mut events).await, None);

        let setting = "/api/v1/settings/aiLlmConnection";
        server.data("DELETE", setting, &admin, Value::Null).await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn without_a_model_the_stream_says_so() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let path = conversation(&server, &admin).await;
        let mut events = ask(&server, &admin, &path, "one").await;
        assert_eq!(
            data(next_event(&mut events).await),
            json!({"type": "error", "message": "LLM is not configured"})
        );
        assert_eq!(contents(&server, &admin, &path).await, ["user one"]);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn leaving_and_signing_out_stop_an_answer() {
        let llm = FakeLlm::start().await;
        let (server, admin) = llm.serve().await;
        let (_, user) = server.user(&admin, "user@example.test").await;
        let path = conversation(&server, &user).await;

        // The client leaves: the model is not left running.
        let events = ask(&server, &user, &path, "one").await;
        let mut call = llm.accept().await;
        call.start_events().await;
        drop(events);
        call.closed().await;

        // The session ends while the model answers: the answer is not saved.
        let mut events = ask(&server, &user, &path, "two").await;
        let mut call = llm.accept().await;
        call.start_events().await;
        call.piece("secret").await;
        next_event(&mut events).await;
        server
            .data("DELETE", "/api/v1/auth/session", &user, Value::Null)
            .await;
        call.done().await;
        assert_eq!(data(next_event(&mut events).await)["type"], "error");
        let user = server
            .sign_in("user@example.test", "Synthetic-User-1")
            .await;
        assert_eq!(
            contents(&server, &user, &path).await,
            ["user one", "user two"]
        );
    }
}
