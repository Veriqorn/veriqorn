//! Account administration.

use crate::server::{
    auth::{AdminUser, CurrentUser, SessionOnly, admin_required, confirm_admin},
    db::Connection,
    error::HttpError,
    http::{JsonBody, Reply, no_content, ok},
    routes::Routes,
    state::ServerState,
    validation::{is_email, is_strong_password, row_id},
};
use axum::{
    extract::{Path, State},
    response::Response,
};
use serde_json::{Value, json};
use tokio_postgres::{Row, Transaction, error::SqlState};

const USERS: &str = "/api/v1/users";
const USER: &str = "/api/v1/users/{id}";

pub fn routes() -> Routes {
    Routes::default()
        .get(USERS, list)
        .post(USERS, create)
        .put(USER, update)
        .delete(USER, remove)
}

fn invalid(message: &'static str) -> HttpError {
    HttpError::bad_request("USER_VALIDATION", message)
}

fn not_found() -> HttpError {
    HttpError::not_found("USER_NOT_FOUND", "User not found")
}

fn email_taken() -> HttpError {
    HttpError::conflict(
        "USER_EMAIL_TAKEN",
        "A user with this email address already exists",
    )
}

fn user_id(value: &str) -> Result<i32, HttpError> {
    row_id(value, || invalid("Invalid user id"), not_found)
}

fn public_user(row: &Row) -> Value {
    json!({
        "id": row.get::<_, i32>("id"),
        "name": row.get::<_, &str>("name"),
        "email": row.get::<_, &str>("email"),
        "role": row.get::<_, &str>("role"),
    })
}

/// The fields of a create or update request. `null` means "not given".
struct Input {
    name: Option<String>,
    email: Option<String>,
    password: Option<String>,
    role: Option<String>,
}

impl Input {
    fn read(body: &Value) -> Result<Self, HttpError> {
        let text = |name: &str, message: &'static str| match body.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) if !value.contains('\0') => Ok(Some(value.clone())),
            Some(_) => Err(invalid(message)),
        };
        let input = Self {
            name: text("name", "name must be a string")?
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty()),
            email: text("email", "email must be a valid email address")?
                .map(|email| email.trim().to_owned()),
            password: text("password", "password must be a string")?,
            role: text("role", "Invalid user role")?,
        };
        if input.email.as_deref().is_some_and(|email| !is_email(email)) {
            return Err(invalid("email must be a valid email address"));
        }
        if input
            .password
            .as_deref()
            .is_some_and(|password| !is_strong_password(password))
        {
            return Err(HttpError::bad_request(
                "PASSWORD_POLICY",
                "Password must be 12-128 characters and contain at least three character classes",
            ));
        }
        if input
            .role
            .as_deref()
            .is_some_and(|role| !["admin", "user", "kb_viewer"].contains(&role))
        {
            return Err(invalid("Invalid user role"));
        }
        Ok(input)
    }
}

async fn list(
    State(state): State<ServerState>,
    AdminUser(_): AdminUser,
) -> Result<Reply, HttpError> {
    let rows = state
        .db()
        .await?
        .query(
            r#"SELECT id, name, email, role::text AS role FROM public."user" ORDER BY id"#,
            &[],
        )
        .await?;
    Ok(ok(rows.iter().map(public_user).collect::<Vec<_>>()))
}

async fn create(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let input = Input::read(&body)?;
    let (Some(email), Some(password)) = (input.email, input.password) else {
        return Err(invalid("email and password are required"));
    };
    let name = input.name.unwrap_or_else(|| email.clone());
    let role = input.role.unwrap_or_else(|| "user".into());
    let hash = state.passwords.hash(&password).await?;
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, &admin).await?;
    let row = transaction
        .query_opt(
            r#"
        INSERT INTO public."user" (name, email, password, role)
        VALUES ($1, $2, $3, $4::text::public.user_role_enum)
        ON CONFLICT (email) DO NOTHING
        RETURNING id, name, email, role::text AS role
    "#,
            &[&name, &email, &hash, &role],
        )
        .await?
        .ok_or_else(email_taken)?;
    transaction.commit().await?;
    Ok(ok(public_user(&row)))
}

async fn update(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let id = user_id(&id)?;
    let input = Input::read(&body)?;
    let hash = match &input.password {
        Some(password) => Some(state.passwords.hash(password).await?),
        None => None,
    };
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    let admins = lock_accounts(&transaction, &admin, id).await?;
    if input.role.as_deref().is_some_and(|role| role != "admin") {
        keep_an_admin(&admins, id)?;
    }
    // A new password ends the sessions of the account.
    let row = transaction
        .query_opt(
            r#"
        UPDATE public."user" SET
            name = COALESCE($2, name),
            email = COALESCE($3, email),
            password = COALESCE($4, password),
            "sessionVersion" = "sessionVersion" + CASE WHEN $4::text IS NULL THEN 0 ELSE 1 END,
            role = COALESCE($5::text::public.user_role_enum, role)
        WHERE id = $1
        RETURNING id, name, email, role::text AS role
    "#,
            &[&id, &input.name, &input.email, &hash, &input.role],
        )
        .await
        .map_err(|error| match error.code() {
            Some(&SqlState::UNIQUE_VIOLATION) => email_taken(),
            _ => error.into(),
        })?
        .ok_or_else(not_found)?;
    transaction.commit().await?;
    Ok(ok(public_user(&row)))
}

async fn remove(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    Path(id): Path<String>,
) -> Result<Response, HttpError> {
    let id = user_id(&id)?;
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    let admins = lock_accounts(&transaction, &admin, id).await?;
    keep_an_admin(&admins, id)?;
    // Memberships follow the account by foreign key. These rows have none.
    transaction
        .execute(r#"DELETE FROM public.api_key WHERE "userId" = $1"#, &[&id])
        .await?;
    transaction
        .execute(
            r#"DELETE FROM public.chat_conversation WHERE "userId" = $1"#,
            &[&id],
        )
        .await?;
    let deleted = transaction
        .execute(r#"DELETE FROM public."user" WHERE id = $1"#, &[&id])
        .await?;
    if deleted == 0 {
        return Err(not_found());
    }
    transaction.commit().await?;
    Ok(no_content())
}

/// Checks the caller again, like [`confirm_admin`], and returns the ids of all
/// administrators. Their rows and the row of the target stay locked, so two
/// changes of accounts wait for each other. One statement takes all the locks in
/// the order of the ids: two of them would let two administrators who change
/// each other end in a deadlock.
async fn lock_accounts(
    transaction: &Transaction<'_>,
    caller: &CurrentUser,
    target: i32,
) -> Result<Vec<i32>, HttpError> {
    let admins: Vec<i32> = transaction
        .query(
            r#"
        SELECT id, role = 'admin' FROM public."user"
        WHERE role = 'admin' OR id = $1 ORDER BY id FOR UPDATE
    "#,
            &[&target],
        )
        .await?
        .iter()
        .filter(|row| row.get(1))
        .map(|row| row.get(0))
        .collect();
    if admins.contains(&caller.id) {
        Ok(admins)
    } else {
        Err(admin_required())
    }
}

/// Refuses a change that would leave the installation without an administrator.
fn keep_an_admin(admins: &[i32], id: i32) -> Result<(), HttpError> {
    if admins == [id] {
        return Err(HttpError::conflict(
            "LAST_ADMIN",
            "The last administrator cannot be removed",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;

    #[test]
    fn input_problems_keep_their_codes() {
        let code = |body: Value| Input::read(&body).map(|_| ()).map_err(|error| error.code);
        assert_eq!(code(json!({"name": null, "email": " a@b.co "})), Ok(()));
        assert_eq!(code(json!({"email": "x"})), Err("USER_VALIDATION"));
        assert_eq!(code(json!({"name": 1})), Err("USER_VALIDATION"));
        assert_eq!(code(json!({"role": "root"})), Err("USER_VALIDATION"));
        assert_eq!(code(json!({"password": "short"})), Err("PASSWORD_POLICY"));
        assert_eq!(code(json!(null)), Ok(()));
        let input = Input::read(&json!({"email": " a@b.co ", "name": "  "})).unwrap();
        assert_eq!(input.email.as_deref(), Some("a@b.co"));
        assert!(input.name.is_none());
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn administrators_manage_users_and_one_always_stays() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let path = format!("{USERS}/{id}");

        let refused = server.refusal("GET", USERS, &user, Value::Null).await;
        assert_eq!(refused, "403 ADMIN_REQUIRED");
        let again = json!({"email": "user@example.test", "password": "Synthetic-User-1"});
        let refused = server.refusal("POST", USERS, &admin, again).await;
        assert_eq!(refused, "409 USER_EMAIL_TAKEN");
        let first = format!("{USERS}/1");
        let refused = server.refusal("DELETE", &first, &admin, Value::Null).await;
        assert_eq!(refused, "409 LAST_ADMIN");
        let refused = server
            .refusal("PUT", &first, &admin, json!({"role": "user"}))
            .await;
        assert_eq!(refused, "409 LAST_ADMIN");

        let updated = server
            .data("PUT", &path, &admin, json!({"role": "kb_viewer"}))
            .await;
        assert_eq!(updated["role"], "kb_viewer");
        server.data("DELETE", &path, &admin, Value::Null).await;
        let refused = server
            .refusal("GET", "/api/v1/me", &user, Value::Null)
            .await;
        assert!(refused.starts_with("401"), "{refused}");
    }

    const DEMOTE: &str =
        r#"UPDATE public."user" SET role = 'user' WHERE email = 'second@example.test'"#;
    const PROMOTE: &str =
        r#"UPDATE public."user" SET role = 'admin' WHERE email = 'second@example.test'"#;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (_, second) = server.user(&admin, "second@example.test").await;
        let (id, _) = server.user(&admin, "user@example.test").await;
        let path = format!("{USERS}/{id}");
        let db = server.database.db().await;
        let new = json!({"email": "new@example.test", "password": "Synthetic-User-1"});
        let password = json!({"password": "Synthetic-User-2", "name": "Changed"});
        for (method, path, body) in [
            ("POST", USERS, new),
            ("PUT", path.as_str(), password),
            ("DELETE", path.as_str(), Value::Null),
        ] {
            db.batch_execute(PROMOTE).await.unwrap();
            let refused = server
                .refusal_after(DEMOTE, method, path, &second, body)
                .await;
            assert_eq!(refused, "403 ADMIN_REQUIRED", "{method}");
        }
        let users = server.data("GET", USERS, &admin, Value::Null).await;
        assert_eq!(users.as_array().unwrap().len(), 3);
        assert!(!users.to_string().contains("Changed"), "{users}");
        server
            .sign_in("user@example.test", "Synthetic-User-1")
            .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn two_administrators_cannot_remove_each_other() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, second) = server.user(&admin, "second@example.test").await;
        let mut db = server.database.db().await;
        db.batch_execute(PROMOTE).await.unwrap();

        // Both requests are let in, then wait for the same rows.
        let open = db.transaction().await.unwrap();
        open.execute(r#"SELECT id FROM public."user" FOR UPDATE"#, &[])
            .await
            .unwrap();
        let path = format!("{USERS}/{id}");
        let (one, two, ()) = tokio::join!(
            server.call("DELETE", &path, &admin, Value::Null),
            server.call("DELETE", "/api/v1/users/1", &second, Value::Null),
            async {
                server.database.wait_for_blocked(2).await;
                open.commit().await.unwrap();
            }
        );
        let mut statuses = [one.0.as_u16(), two.0.as_u16()];
        statuses.sort_unstable();
        assert_eq!(statuses, [204, 403], "{} {}", one.1, two.1);
        let left = r#"SELECT count(*) FROM public."user" WHERE role = 'admin'"#;
        let left: i64 = db.query_one(left, &[]).await.unwrap().get(0);
        assert_eq!(left, 1);
    }

    /// Whoever got hold of a key must lose the access together with it.
    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_api_key_gives_nobody_lasting_access() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let key = async |token: &str| {
            let keys = "/api/v1/me/api-keys";
            let key = server.data("POST", keys, token, json!({"name": "ci"}));
            key.await["key"].as_str().unwrap().to_owned()
        };
        let (of_admin, of_user) = (key(&admin).await, key(&user).await);
        let project = json!({"name": "Shop"});
        let project = server
            .data("POST", "/api/v1/projects", &admin, project)
            .await;
        let members = format!("/api/v1/projects/{}/members", project["id"]).replace('"', "");
        let old_members = members.replace("members", "memberships");

        let account = format!("{USERS}/{id}");
        let new =
            json!({"email": "new@example.test", "password": "Synthetic-User-1", "role": "admin"});
        let password = json!({"password": "Synthetic-User-2"});
        let own =
            json!({"currentPassword": "Synthetic-Admin-1", "newPassword": "Synthetic-Admin-2"});
        let owner = json!({"userId": id, "projectRole": "owner"});
        let activate = "/api/v1/system/storage/connections/installation/activate";
        let secret = "/api/v1/ai/auto-index/webhook-secrets/regenerations";
        for (method, path, body) in [
            ("POST", USERS, new),
            ("PUT", &account, password),
            ("PUT", &account, json!({"role": "admin"})),
            ("DELETE", &account, Value::Null),
            ("PUT", "/api/v1/me", json!({"name": "Changed"})),
            ("POST", "/api/v1/me", json!({"name": "Changed"})),
            ("PUT", "/profile", json!({"name": "Changed"})),
            ("POST", "/api/v1/me/password", own),
            ("POST", "/api/v1/me/api-keys", json!({"name": "copy"})),
            ("POST", &members, owner.clone()),
            ("POST", &old_members, owner),
            ("POST", "/api/v1/system/storage/connections", json!({})),
            ("POST", activate, Value::Null),
            ("POST", secret, json!({"provider": "github"})),
            (
                "PUT",
                "/api/v1/settings/webhookSecrets",
                json!({"value": {"github": "chosen"}}),
            ),
            (
                "POST",
                "/settings/webhookSecrets",
                json!({"value": {"github": "chosen"}}),
            ),
        ] {
            let refused = server.refusal(method, path, &of_admin, body).await;
            assert_eq!(refused, "403 API_KEY_NEEDS_SESSION", "{method} {path}");
        }
        let settings = r#"SELECT count(*) FROM public.settings WHERE key = 'webhookSecrets'"#;
        let db = server.database.db().await;
        let settings: i64 = db.query_one(settings, &[]).await.unwrap().get(0);
        assert_eq!(settings, 0);

        // A key still reads, and does the work that ends with it.
        let users = server.data("GET", USERS, &of_admin, Value::Null).await;
        assert_eq!(users.as_array().unwrap().len(), 2);
        for path in ["/api/v1/me", &members, "/api/v1/system/storage"] {
            server.data("GET", path, &of_admin, Value::Null).await;
        }
        let logo = "/api/v1/settings/branding/logo";
        server.data("GET", logo, &of_admin, Value::Null).await;
        let run = json!({"name": "Nightly"});
        let runs = "/api/v1/projects/default/runs";
        server.data("POST", runs, &of_admin, run).await;
        // Who may not do it at all learns only that.
        let refused = server.refusal("GET", USERS, &of_user, Value::Null).await;
        assert_eq!(refused, "403 ADMIN_REQUIRED");
        let refused = server.refusal("DELETE", &account, &of_user, Value::Null);
        assert_eq!(refused.await, "403 ADMIN_REQUIRED");
    }
}
