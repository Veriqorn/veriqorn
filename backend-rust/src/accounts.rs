use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

fn writer(state: &AppState) -> Result<&tokio_postgres::Client, ApiError> {
    state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_WRITES_DISABLED",
            "Rust writes are disabled".into(),
        )
    })
}

fn update_failed(_: tokio_postgres::Error) -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "ACCOUNT_WRITE_FAILED",
        "Unable to update account".into(),
    )
}

pub(super) async fn revoke_sessions(
    State(state): State<AppState>,
    Path(user_id): Path<i32>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    writer(&state)?
        .execute(
            r#"
        UPDATE public."user" SET "sessionVersion" = "sessionVersion" + 1 WHERE id = $1
    "#,
            &[&user_id],
        )
        .await
        .map_err(update_failed)?;
    Ok(Json(json!({"userId": user_id, "completed": true})))
}

#[derive(Deserialize)]
pub(super) struct ProfileName {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PasswordHash {
    expected_session_version: i32,
    password_hash: String,
}

pub(super) async fn update_password_hash(
    State(state): State<AppState>,
    Path(user_id): Path<i32>,
    headers: HeaderMap,
    Json(input): Json<PasswordHash>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if input.password_hash.len() != 60 || !input.password_hash.starts_with("$2b$12$") {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PASSWORD_HASH",
            "Invalid password hash".into(),
        ));
    }
    let changed = writer(&state)?
        .execute(
            r#"
        UPDATE public."user" SET password = $3, "sessionVersion" = $2 + 1
        WHERE id = $1 AND COALESCE("sessionVersion", 0) = $2
    "#,
            &[
                &user_id,
                &input.expected_session_version,
                &input.password_hash,
            ],
        )
        .await
        .map_err(update_failed)?;
    Ok(Json(json!({"userId": user_id, "updated": changed == 1})))
}

pub(super) async fn update_profile(
    State(state): State<AppState>,
    Path(user_id): Path<i32>,
    headers: HeaderMap,
    Json(input): Json<ProfileName>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let row = writer(&state)?.query_opt(r#"
        UPDATE public."user" SET name = $2 WHERE id = $1
        RETURNING json_build_object('sub', id::text, 'name', name, 'email', email, 'role', role::text)
    "#, &[&user_id, &input.name]).await.map_err(update_failed)?;
    let user = row.map_or(Value::Null, |row| row.get::<_, Value>(0));
    Ok(Json(json!({"userId": user_id, "user": user})))
}
