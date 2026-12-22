use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

pub(super) fn valid_key_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionUser {
    user_id: i32,
    version: i32,
}

pub(super) async fn lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<SessionUser>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if input.user_id <= 0 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_USER_ID",
            "Invalid user ID".into(),
        ));
    }
    let user = read_session_user(&state, input.user_id, input.version).await?;
    Ok(Json(json!({"userId": input.user_id, "user": user})))
}

pub(super) async fn read_session_user(
    state: &AppState,
    user_id: i32,
    version: i32,
) -> Result<Value, ApiError> {
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let user = fetch_session_user(&state.db, user_id, version)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "SESSION_LOOKUP_UNAVAILABLE",
                "Unable to read session user".into(),
            )
        })?;
    Ok(user.unwrap_or(Value::Null))
}

/// Reads the account behind a session, or `None` when the session was revoked.
pub(crate) async fn fetch_session_user(
    client: &Client,
    user_id: i32,
    version: i32,
) -> Result<Option<Value>, Error> {
    let row = client
        .query_opt(
            r#"
        SELECT json_build_object('sub', id::text, 'email', email, 'name', name, 'role', role::text)
        FROM public."user" WHERE id = $1 AND COALESCE("sessionVersion", 0) = $2
    "#,
            &[&user_id, &version],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ApiKeyLookup {
    key_hash: String,
}

pub(super) async fn lookup_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<ApiKeyLookup>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if !valid_key_hash(&input.key_hash) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_KEY_HASH",
            "Invalid key hash".into(),
        ));
    }
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let key = fetch_api_key(&state.db, &input.key_hash)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "API_KEY_LOOKUP_UNAVAILABLE",
                "Unable to read API key user".into(),
            )
        })?;
    Ok(Json(json!({"key": key})))
}

/// Reads an API key and its account by the SHA-256 hash of the raw key.
pub(crate) async fn fetch_api_key(client: &Client, key_hash: &str) -> Result<Option<Value>, Error> {
    let row = client.query_opt(r#"
        SELECT json_build_object('id', key.id, 'expiresAt', key."expiresAt",
            'user', json_build_object('sub', account.id::text, 'email', account.email, 'name', account.name, 'role', account.role::text))
        FROM public.api_key AS key JOIN public."user" AS account ON account.id = key."userId"
        WHERE key."keyHash" = $1
    "#, &[&key_hash]).await?;
    Ok(row.map(|row| row.get(0)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ApiKeyTouch {
    id: i32,
    key_hash: String,
    used_at: String,
    time_zone: String,
}

pub(super) async fn touch_api_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<ApiKeyTouch>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if input.id <= 0 || !valid_key_hash(&input.key_hash) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_API_KEY",
            "Invalid API key".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_WRITES_DISABLED",
            "Rust writes are disabled".into(),
        )
    })?;
    let updated = record_api_key_use(
        writer,
        input.id,
        &input.key_hash,
        &input.used_at,
        &input.time_zone,
    )
    .await
    .map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "API_KEY_TOUCH_FAILED",
            "Unable to update API key usage".into(),
        )
    })?;
    Ok(Json(json!({"id": input.id, "updated": updated})))
}

/// Stores the last use of a key. Returns `false` when the key no longer exists,
/// so a revoked key is never written back.
pub(crate) async fn record_api_key_use(
    client: &Client,
    id: i32,
    key_hash: &str,
    used_at: &str,
    time_zone: &str,
) -> Result<bool, Error> {
    let changed = client
        .execute(
            r#"
        UPDATE public.api_key SET "lastUsedAt" = $3::text::timestamptz AT TIME ZONE $4
        WHERE id = $1 AND "keyHash" = $2
    "#,
            &[&id, &key_hash, &used_at, &time_zone],
        )
        .await?;
    Ok(changed == 1)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectAccess {
    user_id: i32,
    roles: Vec<String>,
}

pub(super) async fn project_access(
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(input): Json<ProjectAccess>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let row = state
        .db
        .query_one(
            r#"
        SELECT EXISTS (
            SELECT 1 FROM public."user" AS account
            JOIN public.project AS project ON project.id = $2 AND NOT project."isArchived"
            WHERE account.id = $1 AND (
                account.role::text = 'admin' OR EXISTS (
                    SELECT 1 FROM public.project_membership AS member
                    WHERE member."userId" = account.id AND member."projectId" = $2
                      AND member."projectRole"::text = ANY($3::text[])
                )
            )
        )
    "#,
            &[&input.user_id, &project, &input.roles],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "PROJECT_LOOKUP_UNAVAILABLE",
                "Unable to read project membership".into(),
            )
        })?;
    let allowed: bool = row.get(0);
    Ok(Json(
        json!({"projectId": project, "userId": input.user_id, "allowed": allowed}),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectAudience {
    user_id: i32,
    project_ids: Vec<String>,
}

pub(super) async fn subscribed_projects(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<ProjectAudience>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let row = state
        .db
        .query_one(
            r#"
        SELECT COALESCE(json_agg(project.id ORDER BY project.id), '[]'::json)
        FROM public."user" AS account
        JOIN public.project AS project ON project.id = ANY($2::text[]) AND NOT project."isArchived"
        WHERE account.id = $1 AND (
            account.role::text = 'admin' OR EXISTS (
                SELECT 1 FROM public.project_membership AS member
                WHERE member."userId" = account.id AND member."projectId" = project.id
            )
        )
    "#,
            &[&input.user_id, &input.project_ids],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "PROJECT_LOOKUP_UNAVAILABLE",
                "Unable to read project memberships".into(),
            )
        })?;
    let project_ids: Value = row.get(0);
    Ok(Json(
        json!({"userId": input.user_id, "projectIds": project_ids}),
    ))
}
