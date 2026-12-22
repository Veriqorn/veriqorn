//! Sign-in and sign-out.

use crate::server::{
    auth::{CurrentUser, password, session},
    error::HttpError,
    http::{JsonBody, Reply, cookies, ok},
    routes::Routes,
    state::ServerState,
    validation::check,
};
use axum::{
    extract::State,
    http::{Method, header::SET_COOKIE},
};
use serde_json::{Value, json};

const SESSION: &str = "/api/v1/auth/session";

pub fn routes() -> Routes {
    Routes::default()
        .post(SESSION, create_session)
        .get(SESSION, read_session)
        .delete(SESSION, delete_session)
        .legacy(Method::POST, "/api/v1/auth/login", SESSION, create_session)
        .legacy(Method::POST, "/api/v1/auth/logout", SESSION, delete_session)
        .legacy(Method::POST, "/auth/login", SESSION, create_session)
        .legacy(Method::POST, "/auth/logout", SESSION, delete_session)
}

/// The account as sessions and profiles show it. The id is a string here and a
/// number in `/users`, as in the shared contracts.
pub(super) fn session_user(user: &CurrentUser) -> Value {
    json!({
        "id": user.id.to_string(),
        "name": user.name,
        "email": user.email,
        "role": user.role,
        "avatar": null,
    })
}

async fn create_session(
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let (email, password) = check(
        &body,
        "AUTH_VALIDATION",
        "Email and password are required",
        |fields| {
            (
                fields.text("email").email().required(),
                fields.text("password").min(1).required(),
            )
        },
    )?;

    // The connection returns to the pool before bcrypt starts.
    let row = state
        .db()
        .await?
        .query_opt(
            r#"
        SELECT json_build_object('sub', id::text, 'email', email, 'name', name, 'role', role::text),
            password, COALESCE("sessionVersion", 0)
        FROM public."user" WHERE email = $1
    "#,
            &[&email],
        )
        .await?;
    let stored = row.as_ref().map(|row| row.get::<_, &str>(1));
    let matches = state.passwords.verify(&password, stored).await?;
    let (Some(row), Some(stored), true) = (&row, stored, matches) else {
        return Err(HttpError::unauthorized(
            "AUTH_INVALID",
            "Invalid email or password",
        ));
    };
    let user = CurrentUser::from_account(&row.get(0))?;

    if password::is_outdated(stored) {
        let upgraded = state.passwords.hash(&password).await?;
        // Does nothing when the password changed meanwhile. The token below is
        // then already void, because that change raised the session version.
        state
            .db()
            .await?
            .execute(
                r#"UPDATE public."user" SET password = $3 WHERE id = $1 AND password = $2"#,
                &[&user.id, &stored, &upgraded],
            )
            .await?;
    }

    let token = session::issue_token(&state, &user, row.get(2))?;
    Ok(ok(json!({"user": session_user(&user)}))
        .with_header(SET_COOKIE, cookies::session_cookie(&state.config, &token)))
}

async fn read_session(user: CurrentUser) -> Reply {
    ok(json!({"user": session_user(&user)}))
}

/// Ends every session of the account, not only this one.
async fn delete_session(
    State(state): State<ServerState>,
    user: CurrentUser,
) -> Result<Reply, HttpError> {
    session::end_sessions(&state, user.id).await?;
    Ok(ok(json!({"message": "Logged out successfully"}))
        .with_header(SET_COOKIE, cookies::expired_session_cookie(&state.config)))
}

#[cfg(test)]
mod tests {
    use crate::server::testing::{ADMIN_EMAIL, TestServer};
    use serde_json::{Value, json};

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_session_starts_and_ends() {
        let server = TestServer::start().await;
        let wrong = json!({"email": ADMIN_EMAIL, "password": "wrong"});
        for path in [super::SESSION, "/auth/login", "/api/v1/auth/login"] {
            let refused = server.refusal("POST", path, "", wrong.clone()).await;
            assert_eq!(refused, "401 AUTH_INVALID");
        }
        let admin = server.admin().await;
        let session = server
            .data("GET", super::SESSION, &admin, Value::Null)
            .await;
        assert_eq!(session["user"]["role"], "admin");
        let refused = server.refusal("GET", super::SESSION, "", Value::Null).await;
        assert!(refused.starts_with("401"), "{refused}");
        let (status, _) = server
            .call("DELETE", super::SESSION, &admin, Value::Null)
            .await;
        assert!(status.is_success());
    }
}
