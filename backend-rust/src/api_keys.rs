use crate::{ApiError, AppState, require_internal_token, session_users::valid_key_hash};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewApiKey {
    pub(crate) key_hash: String,
    pub(crate) key_prefix: String,
    pub(crate) name: String,
    pub(crate) expires_at: Option<String>,
    pub(crate) time_zone: String,
}

fn write_failed(_: tokio_postgres::Error) -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "API_KEY_WRITE_FAILED",
        "Unable to update API keys".into(),
    )
}

fn api_key_writer(state: &AppState) -> Result<&tokio_postgres::Client, ApiError> {
    state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_WRITES_DISABLED",
            "Rust writes are disabled".into(),
        )
    })
}

pub(super) async fn create(
    State(state): State<AppState>,
    Path(user_id): Path<i32>,
    headers: HeaderMap,
    Json(input): Json<NewApiKey>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if user_id <= 0 || !valid_key_hash(&input.key_hash) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_API_KEY",
            "Invalid API key".into(),
        ));
    }
    let key = insert_api_key(api_key_writer(&state)?, user_id, &input)
        .await
        .map_err(write_failed)?
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                "USER_NOT_FOUND",
                "User not found".into(),
            )
        })?;
    Ok(Json(json!({"userId": user_id, "key": key})))
}

/// Stores a key and returns it, or `None` when the account does not exist.
pub(crate) async fn insert_api_key(
    client: &Client,
    user_id: i32,
    input: &NewApiKey,
) -> Result<Option<Value>, Error> {
    let row = client
        .query_opt(
            r#"
        WITH inserted AS (
            INSERT INTO public.api_key ("userId", "keyHash", "keyPrefix", name, "expiresAt")
            SELECT account.id, $2, $3, $4, $5::text::timestamptz AT TIME ZONE $6
            FROM public."user" AS account WHERE account.id = $1
            RETURNING id, "keyPrefix", name, "createdAt", "lastUsedAt", "expiresAt"
        ) SELECT row_to_json(inserted) FROM inserted
    "#,
            &[
                &user_id,
                &input.key_hash,
                &input.key_prefix,
                &input.name,
                &input.expires_at,
                &input.time_zone,
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

pub(super) async fn revoke(
    State(state): State<AppState>,
    Path((user_id, key_id)): Path<(i32, i32)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let deleted = delete_api_key(api_key_writer(&state)?, user_id, key_id)
        .await
        .map_err(write_failed)?;
    Ok(Json(
        json!({"userId": user_id, "keyId": key_id, "deleted": deleted}),
    ))
}

/// Deletes a key that belongs to the account.
pub(crate) async fn delete_api_key(
    client: &Client,
    user_id: i32,
    key_id: i32,
) -> Result<bool, Error> {
    let deleted = client
        .execute(
            "DELETE FROM public.api_key WHERE id = $1 AND \"userId\" = $2",
            &[&key_id, &user_id],
        )
        .await?;
    Ok(deleted == 1)
}

pub(super) async fn list(
    State(state): State<AppState>,
    Path(user_id): Path<i32>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let _permit = state.read_slots.try_acquire().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let keys = fetch_api_keys(&state.db, user_id).await.map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "API_KEY_LOOKUP_UNAVAILABLE",
            "Unable to list API keys".into(),
        )
    })?;
    Ok(Json(json!({"userId": user_id, "keys": keys})))
}

/// Lists the keys of an account, newest first. Hashes are never returned.
pub(crate) async fn fetch_api_keys(client: &Client, user_id: i32) -> Result<Value, Error> {
    let row = client
        .query_one(
            r#"
        SELECT COALESCE(json_agg(keys ORDER BY "createdAt" DESC), '[]'::json)
        FROM (
            SELECT id, "keyPrefix", name, "createdAt", "lastUsedAt", "expiresAt"
            FROM public.api_key WHERE "userId" = $1
        ) AS keys
    "#,
            &[&user_id],
        )
        .await?;
    Ok(row.get(0))
}
