use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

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
    let sql = match action.as_str() {
        "list" => {
            r#"SELECT COALESCE(json_agg(c ORDER BY c."updatedAt" DESC), '[]'::json) FROM public.chat_conversation c WHERE c."userId" = $1"#
        }
        "get" => {
            r#"SELECT row_to_json(c) FROM (SELECT c.*, COALESCE((SELECT json_agg(m ORDER BY m."createdAt" ASC) FROM public.chat_message m WHERE m."conversationId" = c.id), '[]'::json) AS messages FROM public.chat_conversation c WHERE c."userId" = $1 AND c.id = $2) c"#
        }
        "messages" => {
            r#"SELECT COALESCE((SELECT json_agg(m ORDER BY m."createdAt" ASC) FROM public.chat_message m WHERE m."conversationId" = c.id), '[]'::json) FROM public.chat_conversation c WHERE c."userId" = $1 AND c.id = $2"#
        }
        "create" => {
            r#"WITH c AS (INSERT INTO public.chat_conversation ("userId", "projectId", title) VALUES ($1, $2, 'New Chat') RETURNING *) SELECT row_to_json(c) FROM c"#
        }
        "delete" => {
            r#"WITH c AS (DELETE FROM public.chat_conversation WHERE "userId" = $1 AND id = $2 RETURNING id) SELECT row_to_json(c) FROM c"#
        }
        "title" => {
            r#"WITH c AS (UPDATE public.chat_conversation SET title = $3, "updatedAt" = CURRENT_TIMESTAMP WHERE "userId" = $1 AND id = $2 RETURNING *) SELECT row_to_json(c) FROM c"#
        }
        "add-message" => {
            r#"WITH c AS (UPDATE public.chat_conversation SET "updatedAt" = CURRENT_TIMESTAMP WHERE "userId" = $1 AND id = $2 RETURNING id), m AS (INSERT INTO public.chat_message ("conversationId", role, content) SELECT id, $3, $4 FROM c RETURNING *) SELECT row_to_json(m) FROM m"#
        }
        "delete-message" => {
            r#"WITH target AS MATERIALIZED (SELECT m.id, c."userId" FROM public.chat_message m JOIN public.chat_conversation c ON c.id = m."conversationId" WHERE m.id = $2), deleted AS (DELETE FROM public.chat_message m USING target t WHERE m.id = t.id AND t."userId" = $1 RETURNING m.id) SELECT json_build_object('exists', EXISTS(SELECT 1 FROM target), 'deleted', EXISTS(SELECT 1 FROM deleted))"#
        }
        _ => {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Unknown chat operation".into(),
            ));
        }
    };
    let result = match action.as_str() {
        "list" => db.query_opt(sql, &[&input.user_id]).await,
        "create" => {
            db.query_opt(sql, &[&input.user_id, &input.project_id])
                .await
        }
        "title" => {
            db.query_opt(sql, &[&input.user_id, &id, &input.title])
                .await
        }
        "add-message" => {
            db.query_opt(sql, &[&input.user_id, &id, &input.role, &input.content])
                .await
        }
        _ => db.query_opt(sql, &[&input.user_id, &id]).await,
    }
    .map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "CHAT_STORAGE_FAILED",
            "Chat storage failed".into(),
        )
    })?;
    let value: Value = result.map(|r| r.get(0)).ok_or_else(|| {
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
