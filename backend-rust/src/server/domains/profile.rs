//! The signed-in account: profile, password, API keys.

use super::auth::session_user;
use crate::{
    accounts,
    api_keys::{self, NewApiKey},
    server::{
        self,
        auth::{
            CurrentUser, SessionOnly,
            session::{API_KEY_PREFIX, hash_api_key},
        },
        error::HttpError,
        http::{JsonBody, Reply, ok},
        routes::Routes,
        state::ServerState,
        timestamps,
        validation::{check, parse_date_time, row_id, to_iso},
    },
};
use axum::{
    extract::{Path, State},
    http::Method,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

const ME: &str = "/api/v1/me";
const API_KEYS: &str = "/api/v1/me/api-keys";
const API_KEY: &str = "/api/v1/me/api-keys/{id}";
const KEY_TIMESTAMPS: &[&str] = &["createdAt", "lastUsedAt", "expiresAt"];

pub fn routes() -> Routes {
    let mut routes = Routes::default()
        .get(ME, read_profile)
        .post(ME, update_profile)
        .put(ME, update_profile)
        .post("/api/v1/me/password", change_password)
        .get(API_KEYS, list_api_keys)
        .post(API_KEYS, create_api_key)
        .delete(API_KEY, delete_api_key);
    for profile in ["/api/v1/profile", "/profile"] {
        let keys = format!("{profile}/api-keys");
        let key = format!("{keys}/{{id}}");
        routes = routes
            .legacy(Method::GET, profile, ME, read_profile)
            .legacy(Method::PUT, profile, ME, update_profile)
            .legacy(Method::GET, &keys, API_KEYS, list_api_keys)
            .legacy(Method::POST, &keys, API_KEYS, create_api_key)
            .legacy(Method::DELETE, &key, API_KEY, delete_api_key);
    }
    routes
}

fn account_missing() -> HttpError {
    HttpError::not_found("PROFILE_NOT_FOUND", "User not found")
}

async fn read_profile(user: CurrentUser) -> Reply {
    ok(session_user(&user))
}

async fn update_profile(
    State(state): State<ServerState>,
    user: CurrentUser,
    _: SessionOnly,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let name = check(
        &body,
        "PROFILE_VALIDATION",
        "Invalid profile payload",
        |fields| fields.text("name").trim().min(1).column(255).required(),
    )?;
    let saved = accounts::rename_account(&*state.db().await?, user.id, &name)
        .await?
        .ok_or_else(account_missing)?;
    Ok(ok(session_user(&CurrentUser::from_account(&saved)?)))
}

/// Changes the password and ends every session, including the current one.
async fn change_password(
    State(state): State<ServerState>,
    user: CurrentUser,
    _: SessionOnly,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let (current, new) = check(
        &body,
        "PROFILE_VALIDATION",
        "Invalid password payload",
        |fields| {
            (
                fields.text("currentPassword").min(1).required(),
                fields
                    .text("newPassword")
                    .min(12)
                    .max(128)
                    .password_classes()
                    .required(),
            )
        },
    )?;
    let row = state
        .db()
        .await?
        .query_opt(
            r#"SELECT password, COALESCE("sessionVersion", 0) FROM public."user" WHERE id = $1"#,
            &[&user.id],
        )
        .await?
        .ok_or_else(account_missing)?;
    if !state.passwords.verify(&current, Some(row.get(0))).await? {
        return Err(HttpError::bad_request(
            "PROFILE_PASSWORD_INVALID",
            "Current password is incorrect",
        ));
    }
    let hash = state.passwords.hash(&new).await?;
    if !accounts::replace_password(&*state.db().await?, user.id, row.get(1), &hash).await? {
        return Err(HttpError::conflict(
            "PROFILE_SESSION_CHANGED",
            "Session changed during the password update",
        ));
    }
    Ok(ok(json!({"success": true})))
}

async fn list_api_keys(
    State(state): State<ServerState>,
    user: CurrentUser,
) -> Result<Reply, HttpError> {
    let keys = api_keys::fetch_api_keys(&*state.db().await?, user.id).await?;
    Ok(ok(timestamps::publish(keys, KEY_TIMESTAMPS)))
}

/// Returns the raw key once. Only its hash is stored.
async fn create_api_key(
    State(state): State<ServerState>,
    user: CurrentUser,
    _: SessionOnly,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let (expires_at, name) = check(
        &body,
        "PROFILE_VALIDATION",
        "Invalid API key payload",
        |fields| {
            (
                fields.text("expiresAt").date_time().optional(),
                fields.text("name").trim().min(1).column(255).required(),
            )
        },
    )?;
    let mut secret = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut secret)
        .map_err(HttpError::internal)?;
    let key = format!("{API_KEY_PREFIX}{}", server::hex(&secret));
    let input = NewApiKey {
        key_hash: hash_api_key(&key),
        key_prefix: key[..12].to_owned(),
        name,
        expires_at: expires_at.as_deref().and_then(parse_date_time).map(to_iso),
        time_zone: "UTC".into(),
    };
    let saved = api_keys::insert_api_key(&*state.db().await?, user.id, &input)
        .await?
        .ok_or_else(account_missing)?;
    let mut saved = timestamps::publish(saved, KEY_TIMESTAMPS);
    saved["key"] = Value::String(key);
    Ok(ok(saved))
}

async fn delete_api_key(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> Result<Reply, HttpError> {
    let denied = || HttpError::forbidden("PROFILE_FORBIDDEN", "API key not found or access denied");
    let id = row_id(
        &id,
        || HttpError::bad_request("PROFILE_VALIDATION", "Invalid API key id"),
        denied,
    )?;
    if api_keys::delete_api_key(&*state.db().await?, user.id, id).await? {
        Ok(ok(json!({"deleted": true})))
    } else {
        Err(denied())
    }
}

#[cfg(test)]
mod tests {
    use crate::server::testing::TestServer;
    use serde_json::{Value, json};

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn api_keys_and_password_changes() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (_, user) = server.user(&admin, "user@example.test").await;
        let keys = "/api/v1/me/api-keys";

        let created = server
            .data("POST", keys, &user, json!({"name": " ci "}))
            .await;
        let key = created["key"].as_str().unwrap();
        assert!(key.starts_with("qarp_") && created["name"] == "ci");
        let me = server.data("GET", "/api/v1/me", key, Value::Null).await;
        assert_eq!(me["email"], "user@example.test");
        let listed = server.data("GET", keys, &user, Value::Null).await;
        assert!(listed[0]["lastUsedAt"].is_string() && listed[0].get("key").is_none());

        // A key that leaked must not outlive its deletion.
        for path in [keys, "/api/v1/profile/api-keys", "/profile/api-keys"] {
            let refused = server
                .refusal("POST", path, key, json!({"name": "copy"}))
                .await;
            assert_eq!(refused, "403 API_KEY_NEEDS_SESSION", "{path}");
        }
        let listed = server.data("GET", keys, key, Value::Null).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);

        // Another user does not see the key and cannot delete it.
        let path = format!("{keys}/{}", created["id"]);
        assert_eq!(
            server.data("GET", keys, &admin, Value::Null).await,
            json!([])
        );
        let refused = server.refusal("DELETE", &path, &admin, Value::Null).await;
        assert_eq!(refused, "403 PROFILE_FORBIDDEN");
        server.data("DELETE", &path, &user, Value::Null).await;
        let refused = server.refusal("GET", "/api/v1/me", key, Value::Null).await;
        assert!(refused.starts_with("401"), "{refused}");

        // A new password ends the open sessions.
        let change =
            json!({"currentPassword": "Synthetic-User-1", "newPassword": "Synthetic-User-2"});
        server
            .data("POST", "/api/v1/me/password", &user, change)
            .await;
        let refused = server
            .refusal("GET", "/api/v1/me", &user, Value::Null)
            .await;
        assert!(refused.starts_with("401"), "{refused}");
        server
            .sign_in("user@example.test", "Synthetic-User-2")
            .await;
    }
}
