use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Error, GenericClient};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Request {
    user_id: i32,
    id: Option<i32>,
    project_id: Option<i32>,
    title: Option<String>,
    role: Option<String>,
    content: Option<String>,
}

/// The newest messages of a conversation that are read at once. A conversation is
/// full when it has as many.
pub(crate) const MAX_MESSAGES: i64 = 1000;
/// The same limit for the text of these messages, in bytes.
pub(crate) const MAX_TEXT: i64 = 4 * 1024 * 1024;
/// The conversations in the list, those with the last changes.
const MAX_CONVERSATIONS: i64 = 1000;

/// The newest messages of the conversation `c` within `$3` messages and `$4`
/// bytes of text, the oldest first.
const MESSAGES: &str = r#"COALESCE((SELECT json_agg(m ORDER BY m."createdAt" ASC, m.id ASC) FROM public.chat_message m JOIN (SELECT id, row_number() OVER newest AS number, sum(octet_length(content)) OVER newest AS size FROM public.chat_message WHERE "conversationId" = c.id WINDOW newest AS (ORDER BY "createdAt" DESC, id DESC)) AS kept ON kept.id = m.id WHERE kept.number <= $3 AND kept.size <= $4), '[]'::json)"#;

/// One operation on the conversations of a user. The sidecar and the public
/// server both run their statements through [`run`].
#[derive(Clone, Copy)]
pub(crate) enum Operation<'a> {
    List,
    Get(i32),
    Messages(i32),
    Create(Option<i32>),
    Delete(i32),
    Title(i32, Option<&'a str>),
    AddMessage {
        conversation: i32,
        role: Option<&'a str>,
        content: Option<&'a str>,
    },
    /// Answers `{"exists": …, "deleted": …}`.
    DeleteMessage(i32),
}

/// Runs `operation` for `user_id`. `None` means that the user has no such
/// conversation.
pub(crate) async fn run(
    db: &impl GenericClient,
    user_id: i32,
    operation: Operation<'_>,
) -> Result<Option<Value>, Error> {
    let row = match operation {
        Operation::List => {
            db.query_opt(
                r#"SELECT COALESCE(json_agg(c ORDER BY c."updatedAt" DESC, c.id DESC), '[]'::json) FROM (SELECT * FROM public.chat_conversation WHERE "userId" = $1 ORDER BY "updatedAt" DESC, id DESC LIMIT $2) c"#,
                &[&user_id, &MAX_CONVERSATIONS],
            )
            .await?
        }
        Operation::Get(id) => {
            db.query_opt(
                &format!(r#"SELECT row_to_json(c) FROM (SELECT c.*, {MESSAGES} AS messages FROM public.chat_conversation c WHERE c."userId" = $1 AND c.id = $2) c"#),
                &[&user_id, &id, &MAX_MESSAGES, &MAX_TEXT],
            )
            .await?
        }
        Operation::Messages(id) => {
            db.query_opt(
                &format!(r#"SELECT {MESSAGES} FROM public.chat_conversation c WHERE c."userId" = $1 AND c.id = $2"#),
                &[&user_id, &id, &MAX_MESSAGES, &MAX_TEXT],
            )
            .await?
        }
        Operation::Create(project_id) => {
            db.query_opt(
                r#"WITH c AS (INSERT INTO public.chat_conversation ("userId", "projectId", title) VALUES ($1, $2, 'New Chat') RETURNING *) SELECT row_to_json(c) FROM c"#,
                &[&user_id, &project_id],
            )
            .await?
        }
        Operation::Delete(id) => {
            db.query_opt(
                r#"WITH c AS (DELETE FROM public.chat_conversation WHERE "userId" = $1 AND id = $2 RETURNING id) SELECT row_to_json(c) FROM c"#,
                &[&user_id, &id],
            )
            .await?
        }
        Operation::Title(id, title) => {
            db.query_opt(
                r#"WITH c AS (UPDATE public.chat_conversation SET title = $3, "updatedAt" = CURRENT_TIMESTAMP WHERE "userId" = $1 AND id = $2 RETURNING *) SELECT row_to_json(c) FROM c"#,
                &[&user_id, &id, &title],
            )
            .await?
        }
        Operation::AddMessage {
            conversation,
            role,
            content,
        } => {
            db.query_opt(
                r#"WITH c AS (UPDATE public.chat_conversation SET "updatedAt" = CURRENT_TIMESTAMP WHERE "userId" = $1 AND id = $2 RETURNING id), m AS (INSERT INTO public.chat_message ("conversationId", role, content) SELECT id, $3, $4 FROM c RETURNING *) SELECT row_to_json(m) FROM m"#,
                &[&user_id, &conversation, &role, &content],
            )
            .await?
        }
        Operation::DeleteMessage(id) => {
            db.query_opt(
                r#"WITH target AS MATERIALIZED (SELECT m.id, c."userId" FROM public.chat_message m JOIN public.chat_conversation c ON c.id = m."conversationId" WHERE m.id = $2), deleted AS (DELETE FROM public.chat_message m USING target t WHERE m.id = t.id AND t."userId" = $1 RETURNING m.id) SELECT json_build_object('exists', EXISTS(SELECT 1 FROM target), 'deleted', EXISTS(SELECT 1 FROM deleted))"#,
                &[&user_id, &id],
            )
            .await?
        }
    };
    Ok(row.map(|row| row.get(0)))
}

pub(super) async fn execute(
    State(state): State<AppState>,
    Path(action): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Request>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if input.user_id <= 0 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "CHAT_VALIDATION",
            "Invalid user".into(),
        ));
    }
    let write = matches!(
        action.as_str(),
        "create" | "delete" | "title" | "add-message" | "delete-message"
    );
    let db = if write {
        state.writer.as_deref().ok_or_else(|| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "RUST_WRITES_DISABLED",
                "Rust writes are disabled".into(),
            )
        })?
    } else {
        &state.db
    };
    let id = input.id.unwrap_or(0);
    let operation = match action.as_str() {
        "list" => Operation::List,
        "get" => Operation::Get(id),
        "messages" => Operation::Messages(id),
        "create" => Operation::Create(input.project_id),
        "delete" => Operation::Delete(id),
        "title" => Operation::Title(id, input.title.as_deref()),
        "add-message" => Operation::AddMessage {
            conversation: id,
            role: input.role.as_deref(),
            content: input.content.as_deref(),
        },
        "delete-message" => Operation::DeleteMessage(id),
        _ => {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Unknown chat operation".into(),
            ));
        }
    };
    let result = run(db, input.user_id, operation).await.map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "CHAT_STORAGE_FAILED",
            "Chat storage failed".into(),
        )
    })?;
    let value: Value = result.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "CONVERSATION_NOT_FOUND",
            "Conversation not found".into(),
        )
    })?;
    if action == "delete-message" {
        if value["exists"] == false {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                "MESSAGE_NOT_FOUND",
                "Message not found".into(),
            ));
        }
        if value["deleted"] == false {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                "Access denied".into(),
            ));
        }
    }
    Ok(Json(json!({"result": value})))
}
