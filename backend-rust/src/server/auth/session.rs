//! Session tokens and API keys.

use crate::{
    accounts, server,
    server::{
        error::HttpError,
        http::cookies::{self, SESSION_SECONDS},
        state::ServerState,
        timestamps,
    },
    session_users,
};
use axum::{extract::FromRequestParts, http::request::Parts};
use chrono::Utc;
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const API_KEY_PREFIX: &str = "qarp_";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformRole {
    Admin,
    User,
    KbViewer,
}

/// The signed-in account, read from the database on every request.
#[derive(Clone, Debug)]
pub struct CurrentUser {
    pub id: i32,
    pub email: String,
    pub name: String,
    pub role: PlatformRole,
}

impl CurrentUser {
    pub fn is_admin(&self) -> bool {
        self.role == PlatformRole::Admin
    }

    /// Reads the account object that the shared queries return.
    pub(in crate::server) fn from_account(account: &Value) -> Result<Self, HttpError> {
        #[derive(Deserialize)]
        struct Account {
            sub: String,
            email: String,
            name: String,
            role: PlatformRole,
        }
        let account = Account::deserialize(account).map_err(HttpError::internal)?;
        Ok(Self {
            id: account.sub.parse().map_err(HttpError::internal)?,
            email: account.email,
            name: account.name,
            role: account.role,
        })
    }
}

#[derive(Serialize)]
struct Claims<'a> {
    sub: String,
    email: &'a str,
    name: &'a str,
    role: PlatformRole,
    sv: i32,
    iss: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
}

/// Issues a token that the Bun backend also accepts.
pub fn issue_token(
    state: &ServerState,
    user: &CurrentUser,
    session_version: i32,
) -> Result<String, HttpError> {
    let issued_at = now_seconds();
    let claims = serde_json::to_string(&Claims {
        sub: user.id.to_string(),
        email: &user.email,
        name: &user.name,
        role: user.role,
        sv: session_version,
        iss: &state.config.jwt_issuer,
        aud: &state.config.jwt_audience,
        iat: issued_at,
        exp: issued_at + SESSION_SECONDS,
    })
    .map_err(HttpError::internal)?;
    Ok(state.sessions.sign(&claims))
}

/// Resolves a session token or an API key to its account.
pub async fn authenticate(state: &ServerState, token: &str) -> Result<CurrentUser, HttpError> {
    let account = if token.starts_with(API_KEY_PREFIX) {
        api_key_account(state, token).await?
    } else {
        // An unsupported token was not issued by either backend.
        match state.sessions.verify(token, now_seconds()) {
            Ok(Some((id, version))) => {
                session_users::fetch_session_user(&*state.db().await?, id, version).await?
            }
            Ok(None) | Err(_) => None,
        }
    };
    let account =
        account.ok_or_else(|| HttpError::unauthorized("AUTH_INVALID", "Authentication failed"))?;
    CurrentUser::from_account(&account)
}

async fn api_key_account(state: &ServerState, token: &str) -> Result<Option<Value>, HttpError> {
    let hash = hash_api_key(token);
    let db = state.db().await?;
    let Some(mut key) = session_users::fetch_api_key(&db, &hash).await? else {
        return Ok(None);
    };
    let now = timestamps::now();
    let key_fields = timestamps::publish(key.clone(), &["expiresAt"]);
    // Both sides have the same fixed-width UTC format.
    if key_fields["expiresAt"]
        .as_str()
        .is_some_and(|expires_at| expires_at <= now.as_str())
    {
        return Ok(None);
    }
    let id = key["id"]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok())
        .ok_or_else(|| HttpError::internal("API key without an id"))?;
    // No row means the key was revoked after it was read.
    let used = session_users::record_api_key_use(&db, id, &hash, &now, "UTC").await?;
    Ok(used.then(|| key["user"].take()))
}

pub async fn end_sessions(state: &ServerState, user_id: i32) -> Result<(), HttpError> {
    Ok(accounts::end_sessions(&*state.db().await?, user_id).await?)
}

pub fn hash_api_key(key: &str) -> String {
    server::hex(digest::digest(&digest::SHA256, key.as_bytes()).as_ref())
}

fn now_seconds() -> u64 {
    u64::try_from(Utc::now().timestamp()).unwrap_or_default()
}

impl FromRequestParts<ServerState> for CurrentUser {
    type Rejection = HttpError;

    async fn from_request_parts(parts: &mut Parts, state: &ServerState) -> Result<Self, HttpError> {
        let token = cookies::read_token(&parts.headers).ok_or_else(|| {
            HttpError::unauthorized("AUTH_REQUIRED", "Authentication is required")
        })?;
        authenticate(state, token).await
    }
}
