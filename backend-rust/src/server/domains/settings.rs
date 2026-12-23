//! Settings of the installation and of its projects.
//!
//! A setting works on after the API key that has written it is deleted: it names a
//! command for the runner, a server that gets data, or a secret. So only a signed-in
//! user changes one, and a key reads only those without secrets.

use crate::{
    server::{
        ai::{
            auto_index, repositories,
            secrets::{self, REPOSITORIES, Sealer},
        },
        auth::{
            AdminUser, CurrentUser, SessionOnly, admin_required, confirm_admin,
            project::{self, ProjectRole},
        },
        error::HttpError,
        http::{JsonBody, Reply, no_content, ok},
        routes::Routes,
        state::ServerState,
        storage::SETTINGS_KEY as STORAGE_SETTINGS_KEY,
    },
    settings_reads::{BRANDING_LOGO_KEY, MAX_BRANDING_LOGO_BYTES, read_branding_logo},
};
use axum::{
    extract::{DefaultBodyLimit, FromRequest, Query, RawPathParams, Request, State},
    http::{Method, StatusCode, Uri},
    response::Response,
    routing::put,
};
use serde_json::{Value, json};
use tokio_postgres::Transaction;

/// Where Bun kept a second copy of the repositories of the system project.
const SYSTEM_REPOSITORIES: &str = "aiAnalysisRepositories:default";

const SETTING: &str = "/api/v1/settings/{key}";
const LOGO: &str = "/api/v1/settings/branding/logo";
const OLD_SETTING: &str = "/settings/{key}";
const OLD_LOGO: &str = "/settings/logo";

/// The project settings that viewers may read and maintainers may change. Every
/// other key is for administrators, because a setting may hold secrets, indexed
/// source code or service data. Add a key only if its whole value is safe for
/// each member of the project.
const MEMBER_PROJECT_SETTINGS: &[&str] = &["coverageEvidenceConfig"];

/// The other settings that an API key of an administrator may read. Those that
/// [`secrets::covers`] names are shown without their secrets, so it may read them
/// too. Add a name only if no value of it can be a secret.
const WITHOUT_SECRETS: &[&str] = &[
    auto_index::CONFIG,
    BRANDING_LOGO_KEY,
    "aiAnalysisIndexCatalog",
    "aiKbGenerationPrompt",
    "aiKbGenerationTuning",
    "lastIndexedCommits",
    "testCoverageInventory",
    "testCoverageRecommendations",
];

pub fn routes() -> Routes {
    Routes::default()
        .get(SETTING, read)
        .post(SETTING, write)
        .put(SETTING, write)
        .delete(SETTING, delete)
        .get(LOGO, read_logo)
        .add(
            Method::PUT,
            LOGO,
            put(write_logo).layer(DefaultBodyLimit::max(
                MAX_BRANDING_LOGO_BYTES as usize + 1024,
            )),
        )
        .legacy(Method::GET, OLD_SETTING, SETTING, read)
        .legacy(Method::POST, OLD_SETTING, SETTING, write)
        .legacy(Method::DELETE, OLD_SETTING, SETTING, delete)
        .legacy(Method::GET, OLD_LOGO, LOGO, read_logo)
        // Axum selects a static path before considering its method.
        .legacy(Method::POST, OLD_LOGO, "/api/v1/settings/logo", write)
        .legacy(Method::DELETE, OLD_LOGO, "/api/v1/settings/logo", delete)
}

fn key(params: &RawPathParams) -> &str {
    params
        .iter()
        .find_map(|(name, value)| (name == "key").then_some(value))
        .unwrap_or(BRANDING_LOGO_KEY)
}

fn project_id(uri: &Uri) -> Option<String> {
    let Query(pairs) = Query::<Vec<(String, String)>>::try_from_uri(uri).ok()?;
    pairs
        .into_iter()
        .find(|(name, _)| name == "projectId")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn stored_key(key: &str, project_id: Option<&str>) -> Result<String, HttpError> {
    let full = match project_id {
        Some(project_id) => format!("{key}:{project_id}"),
        None => key.to_owned(),
    };
    if key.is_empty() || full.contains('\0') || full.chars().count() > 255 {
        return Err(invalid("Invalid setting key"));
    }
    Ok(full)
}

/// The name of a setting without its project: `<name>:<project>`.
fn name(key: &str) -> &str {
    key.split(':').next().unwrap_or_default()
}

/// Refuses the settings that no caller may read or change here, not even an
/// administrator.
fn refuse_internal(key: &str) -> Result<(), HttpError> {
    if name(key).eq_ignore_ascii_case(STORAGE_SETTINGS_KEY)
        || key.to_ascii_lowercase().contains("privatekey")
    {
        return Err(internal());
    }
    Ok(())
}

/// The indexer writes its catalogs itself, under a lock. Here they are only read.
fn refuse_catalog_change(key: &str) -> Result<(), HttpError> {
    if name(key)
        .to_ascii_lowercase()
        .starts_with("aianalysisindexcatalog")
    {
        return Err(internal());
    }
    Ok(())
}

fn internal() -> HttpError {
    HttpError::forbidden("INTERNAL_SETTING", "This setting is managed internally.")
}

async fn accessible_key(
    state: &ServerState,
    user: &CurrentUser,
    key: &str,
    uri: &Uri,
    role: ProjectRole,
) -> Result<String, HttpError> {
    refuse_internal(key)?;
    let project_id = project_id(uri);
    if !user.is_admin() && (project_id.is_none() || !MEMBER_PROJECT_SETTINGS.contains(&key)) {
        return Err(admin_required());
    }
    if role == ProjectRole::Maintainer {
        refuse_catalog_change(key)?;
    }
    if let Some(id) = &project_id {
        let grant = project::grant(state, user, id).await?;
        grant.require_active()?;
        grant.require(role)?;
    }
    stored_key(key, project_id.as_deref())
}

/// Repeats the checks of [`accessible_key`] in the transaction of a write,
/// because a role can be withdrawn after the request was let in.
async fn confirm_write(
    transaction: &Transaction<'_>,
    user: &CurrentUser,
    key: &str,
    uri: &Uri,
) -> Result<(), HttpError> {
    let Some(id) = project_id(uri) else {
        return confirm_admin(transaction, user).await;
    };
    let role = ProjectRole::Maintainer;
    let grant = project::confirm_active(transaction, user, &id, role).await?;
    if !grant.admin && !MEMBER_PROJECT_SETTINGS.contains(&key) {
        return Err(admin_required());
    }
    Ok(())
}

/// The setting to read for `stored`. The repositories of the system project can
/// be in two settings. Without a project, the one in use is meant.
async fn in_use(state: &ServerState, key: &str, stored: String) -> Result<String, HttpError> {
    if stored != REPOSITORIES || key != REPOSITORIES {
        return Ok(stored);
    }
    let in_effect = repositories::key_in_effect(state).await?;
    Ok(in_effect.unwrap_or(stored))
}

fn invalid(message: &'static str) -> HttpError {
    HttpError::bad_request("SETTING_VALIDATION", message)
}

async fn read(
    user: CurrentUser,
    session: Result<SessionOnly, HttpError>,
    params: RawPathParams,
    uri: Uri,
    State(state): State<ServerState>,
) -> Result<Reply, HttpError> {
    let key = key(&params);
    let stored = accessible_key(&state, &user, key, &uri, ProjectRole::Viewer).await?;
    let open = [MEMBER_PROJECT_SETTINGS, WITHOUT_SECRETS];
    if !secrets::covers(name(key)) && !open.iter().any(|names| names.contains(&name(key))) {
        session?;
    }
    let stored = in_use(&state, key, stored).await?;
    let row = state
        .db()
        .await?
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1",
            &[&stored],
        )
        .await?
        .ok_or_else(|| HttpError::not_found("SETTING_NOT_FOUND", "Setting not found"))?;
    let value: String = row.try_get(0)?;
    let value = if secrets::covers(name(key)) {
        secrets::hide(name(key), &value)
    } else {
        serde_json::from_str(&value).unwrap_or(Value::String(value))
    };
    Ok(ok(json!({ "key": key, "value": value })))
}

async fn write(
    user: CurrentUser,
    session: Result<SessionOnly, HttpError>,
    params: RawPathParams,
    State(state): State<ServerState>,
    request: Request,
) -> Result<Reply, HttpError> {
    let key = key(&params);
    let uri = request.uri().clone();
    let stored = accessible_key(&state, &user, key, &uri, ProjectRole::Maintainer).await?;
    session?;
    let JsonBody(body) = JsonBody::from_request(request, &state).await?;
    let value = body
        .get("value")
        .ok_or_else(|| invalid("value is required"))?;
    // Credentials that the client left out are those of the list that it got.
    let previous = in_use(&state, key, stored.clone()).await?;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_write(&transaction, &user, key, &uri).await?;
    if secrets::covers(name(key)) {
        let sealed = seal(&state, &transaction, name(key), &previous, value).await?;
        let sealed = sealed.to_string();
        upsert(&transaction, &stored, &sealed).await?;
        if stored == REPOSITORIES {
            // The other copy follows, or an emptied list would bring it back.
            transaction
                .execute(
                    r#"UPDATE public.settings SET value = $2, "updatedAt" = now() WHERE key = $1"#,
                    &[&SYSTEM_REPOSITORIES, &sealed],
                )
                .await?;
        }
    } else if let Value::String(raw) = value {
        upsert(&transaction, &stored, raw).await?;
    } else {
        upsert(&transaction, &stored, &value.to_string()).await?;
    }
    transaction.commit().await?;
    Ok(ok(json!({ "key": key })))
}

/// Encrypts the credentials in an AI setting and keeps the stored ones that the
/// client left out.
async fn seal(
    state: &ServerState,
    transaction: &Transaction<'_>,
    name: &str,
    stored: &str,
    value: &Value,
) -> Result<Value, HttpError> {
    let previous = transaction
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1 FOR UPDATE",
            &[&stored],
        )
        .await?;
    let previous: Option<&str> = previous.as_ref().map(|row| row.get(0));
    Sealer::new(state).store(name, value, previous)
}

async fn delete(
    user: CurrentUser,
    session: Result<SessionOnly, HttpError>,
    params: RawPathParams,
    uri: Uri,
    State(state): State<ServerState>,
) -> Result<Response, HttpError> {
    let key = key(&params);
    refuse_internal(key)?;
    if !user.is_admin() {
        return Err(admin_required());
    }
    refuse_catalog_change(key)?;
    session?;
    let stored = stored_key(key, project_id(&uri).as_deref())?;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, &user).await?;
    remove(&transaction, &stored).await?;
    transaction.commit().await?;
    Ok(no_content())
}

async fn read_logo(_: CurrentUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    let db = state.db().await?;
    let (value, too_large) = read_branding_logo(&db).await?;
    if too_large {
        return Err(HttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SETTING_TOO_LARGE",
            "Stored branding logo is too large",
        ));
    }
    Ok(ok(json!({ "value": value })))
}

async fn write_logo(
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let value = body
        .get("value")
        .ok_or_else(|| invalid("value is required"))?;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, &admin).await?;
    match value {
        Value::String(value) => upsert(&transaction, BRANDING_LOGO_KEY, value).await?,
        Value::Null => remove(&transaction, BRANDING_LOGO_KEY).await?,
        _ => return Err(invalid("value must be a string or null")),
    }
    transaction.commit().await?;
    Ok(ok(json!({ "value": value })))
}

async fn upsert(transaction: &Transaction<'_>, key: &str, value: &str) -> Result<(), HttpError> {
    if value.contains('\0') {
        return Err(invalid("Setting value cannot contain a NUL character"));
    }
    if key == BRANDING_LOGO_KEY && value.len() > MAX_BRANDING_LOGO_BYTES as usize {
        return Err(HttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "SETTING_TOO_LARGE",
            "Branding logo is too large",
        ));
    }
    transaction
        .execute(
            r#"INSERT INTO public.settings (key, value) VALUES ($1, $2)
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, "updatedAt" = now()"#,
            &[&key, &value],
        )
        .await?;
    Ok(())
}

async fn remove(transaction: &Transaction<'_>, key: &str) -> Result<(), HttpError> {
    transaction
        .execute("DELETE FROM public.settings WHERE key = $1", &[&key])
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::AiServer;
    use crate::server::testing::TestServer;

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn project_settings_require_membership_and_exclude_service_data() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "settings-user@example.test").await;
        let project = server
            .data(
                "POST",
                "/api/v1/projects",
                &admin,
                json!({"name": "Settings test"}),
            )
            .await;
        let project_id = project["id"].as_str().unwrap();
        let members = format!("/api/v1/projects/{project_id}/members");
        let setting = format!("/api/v1/settings/coverageEvidenceConfig?projectId={project_id}");
        let flags = json!({"includeIndexedTestSources": true});
        let update = json!({"value": flags});
        assert_eq!(
            server.refusal("GET", &setting, &user, Value::Null).await,
            "403 PROJECT_FORBIDDEN"
        );
        server.data("PUT", &setting, &admin, update.clone()).await;
        server
            .data(
                "POST",
                &members,
                &admin,
                json!({"userId": id, "projectRole": "viewer"}),
            )
            .await;
        assert_eq!(
            server.data("GET", &setting, &user, Value::Null).await["value"],
            flags
        );
        assert_eq!(
            server.refusal("PUT", &setting, &user, Value::Null).await,
            "403 PROJECT_FORBIDDEN"
        );

        let catalog = format!("aiAnalysisIndexCatalogFull:{project_id}");
        server
            .database
            .db()
            .await
            .execute(
                "INSERT INTO public.settings (key, value) VALUES ($1, $2)",
                &[&catalog, &"synthetic source"],
            )
            .await
            .unwrap();
        let scoped_catalog =
            format!("/api/v1/settings/aiAnalysisIndexCatalogFull?projectId={project_id}");
        assert_eq!(
            server
                .refusal("GET", &scoped_catalog, &user, Value::Null)
                .await,
            "403 ADMIN_REQUIRED"
        );
        server
            .data(
                "POST",
                &members,
                &admin,
                json!({"userId": id, "projectRole": "maintainer"}),
            )
            .await;
        server.data("PUT", &setting, &user, update).await;
        assert_eq!(
            server.refusal("DELETE", &setting, &user, Value::Null).await,
            "403 ADMIN_REQUIRED"
        );
        for path in [
            scoped_catalog.clone(),
            format!("/settings/aiAnalysisIndexCatalogFull%3A{project_id}?projectId={project_id}"),
            format!("/api/v1/settings/aiConnectors?projectId={project_id}"),
            format!("/api/v1/settings/notifications%3Adestinations?projectId={project_id}"),
        ] {
            for method in ["GET", "POST"] {
                assert_eq!(
                    server.refusal(method, &path, &user, Value::Null).await,
                    "403 ADMIN_REQUIRED"
                );
            }
        }
        assert_eq!(
            server
                .data("GET", &scoped_catalog, &admin, Value::Null)
                .await["value"],
            "synthetic source"
        );
        assert_eq!(
            server
                .refusal("PUT", &scoped_catalog, &admin, Value::Null)
                .await,
            "403 INTERNAL_SETTING"
        );
        assert_eq!(
            server
                .refusal(
                    "GET",
                    "/api/v1/settings/objectStorageConfig",
                    &admin,
                    Value::Null
                )
                .await,
            "403 INTERNAL_SETTING"
        );
        assert_eq!(
            server.call("DELETE", &setting, &admin, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            server.refusal("GET", &setting, &admin, Value::Null).await,
            "404 SETTING_NOT_FOUND"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn secrets_are_closed_to_every_caller() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (_, user) = server.user(&admin, "storage-user@example.test").await;
        let stored = "synthetic secret";
        let keys = [
            STORAGE_SETTINGS_KEY,
            "aiLicenseInstallationPrivateKey",
            "veriqornInstallationPrivateKeyEncrypted",
        ];
        let db = server.database.db().await;
        for key in keys {
            db.execute(
                "INSERT INTO public.settings (key, value) VALUES ($1, $2)",
                &[&key, &stored],
            )
            .await
            .unwrap();
        }
        for path in [
            "/api/v1/settings/objectStorageConfig",
            "/api/v1/settings/objectStorageConfig?projectId=default",
            "/api/v1/settings/OBJECTSTORAGECONFIG",
            "/api/v1/settings/objectStorageConfig%3Adefault",
            "/settings/objectStorageConfig",
            "/api/v1/settings/aiLicenseInstallationPrivateKey",
            "/api/v1/settings/aiLicenseInstallationPrivateKey?projectId=default",
            "/api/v1/settings/ailicenseinstallationprivatekey",
            "/api/v1/settings/aiLicenseInstallation%50rivateKey",
            "/api/v1/settings/veriqornInstallationPrivateKeyEncrypted",
            "/settings/aiLicenseInstallationPrivateKey",
        ] {
            for method in ["GET", "POST", "PUT", "DELETE"] {
                // The old path has no PUT.
                if method == "PUT" && path.starts_with("/settings/") {
                    continue;
                }
                for token in [&admin, &user] {
                    assert_eq!(
                        server
                            .refusal(method, path, token, json!({"value": "other"}))
                            .await,
                        "403 INTERNAL_SETTING",
                        "{method} {path}"
                    );
                }
            }
        }
        for key in keys {
            let value: String = db
                .query_one("SELECT value FROM public.settings WHERE key = $1", &[&key])
                .await
                .unwrap()
                .get(0);
            assert_eq!(value, stored, "{key}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_api_key_changes_no_setting_and_reads_no_secret() {
        const SECRET: &str = "synthetic-secret";
        let ai = AiServer::start(&[], &[]).await;
        let project = ai.project("Shop").await;
        let user = ai.member("user@example.test", &project, "maintainer").await;
        let key = async |token: &str| {
            let keys = "/api/v1/me/api-keys";
            let key = ai.server.data("POST", keys, token, json!({"name": "ci"}));
            key.await["key"].as_str().unwrap().to_owned()
        };
        let (of_admin, of_user) = (key(&ai.admin).await, key(&user).await);
        let profile = json!({
            "id": "p", "name": "P", "commandTemplate": "npx playwright test",
            "ciTriggerUrl": format!("https://ci.example.test/{SECRET}"),
            "ciHeaders": {"authorization": SECRET},
        });
        let connection = json!({
            "provider": "custom", "model": "m", "apiKey": SECRET,
            "endpointUrl": "https://m.example.test",
        });
        let settings = [
            (
                "webhookSecrets".to_owned(),
                json!({"github": SECRET}),
                false,
            ),
            (
                format!("testRerunProfiles?projectId={project}"),
                json!({"profiles": [profile]}),
                false,
            ),
            (
                format!("notification%3Arules?projectId={project}"),
                json!({"destinations": [{"id": "a", "url": format!("https://h.example.test/{SECRET}")}]}),
                false,
            ),
            ("somethingNew".to_owned(), json!({"token": SECRET}), false),
            ("aiLlmConnection".to_owned(), connection, true),
            (
                "aiConnectors".to_owned(),
                json!([{"type": "sentry", "authToken": SECRET}]),
                true,
            ),
            (
                "autoIndexConfig".to_owned(),
                json!({"enabled": false}),
                true,
            ),
            (
                format!("coverageEvidenceConfig?projectId={project}"),
                json!({"includeIndexedTestSources": true}),
                true,
            ),
        ];
        for (setting, value, readable) in settings {
            let body = json!({"value": value});
            let path = format!("/api/v1/settings/{setting}");
            ai.server.data("PUT", &path, &ai.admin, body.clone()).await;
            for path in [path, format!("/settings/{setting}")] {
                for method in ["POST", "PUT", "DELETE"] {
                    if method == "PUT" && path.starts_with("/settings/") {
                        continue;
                    }
                    let refused = ai.server.refusal(method, &path, &of_admin, body.clone());
                    assert_eq!(
                        refused.await,
                        "403 API_KEY_NEEDS_SESSION",
                        "{method} {path}"
                    );
                }
                let (status, reply) = ai.server.call("GET", &path, &of_admin, Value::Null).await;
                assert_eq!(status.is_success(), readable, "{path}: {reply}");
                assert!(!reply.to_string().contains(SECRET), "{path}: {reply}");
                if !readable {
                    assert_eq!(reply["error"]["code"], "API_KEY_NEEDS_SESSION", "{path}");
                }
            }
        }
        let secrets = ai.get("/api/v1/settings/webhookSecrets").await;
        assert_eq!(secrets["value"]["github"], SECRET);

        // The key of a maintainer has no more rights than that of an administrator.
        let setting = format!("/api/v1/settings/coverageEvidenceConfig?projectId={project}");
        let body = json!({"value": {"includeIndexedTestSources": false}});
        let refused = ai.server.refusal("PUT", &setting, &of_user, body.clone());
        assert_eq!(refused.await, "403 API_KEY_NEEDS_SESSION");
        let shown = ai.server.data("GET", &setting, &of_user, Value::Null).await;
        assert_eq!(shown["value"]["includeIndexedTestSources"], true);
        ai.server.data("PUT", &setting, &user, body).await;
        let refused = ai.server.refusal(
            "GET",
            "/api/v1/settings/webhookSecrets",
            &of_user,
            Value::Null,
        );
        assert_eq!(refused.await, "403 ADMIN_REQUIRED");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", "/api/v1/projects", &admin, json!({"name": "Shop"}))
            .await;
        let project_id = project["id"].as_str().unwrap();
        let member = json!({"userId": id, "projectRole": "maintainer"});
        let members = format!("/api/v1/projects/{project_id}/members");
        server.data("POST", &members, &admin, member).await;
        let setting = format!("/api/v1/settings/coverageEvidenceConfig?projectId={project_id}");
        let withdraw = format!(r#"DELETE FROM public.project_membership WHERE "userId" = {id}"#);
        let refused = server
            .refusal_after(&withdraw, "PUT", &setting, &user, json!({"value": {}}))
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        assert_eq!(
            server.refusal("GET", &setting, &admin, Value::Null).await,
            "404 SETTING_NOT_FOUND"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn branding_and_legacy_methods_share_one_setting() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (_, user) = server.user(&admin, "logo-user@example.test").await;
        assert_eq!(
            server.data("GET", OLD_LOGO, &user, Value::Null).await,
            json!({"value": null})
        );
        assert_eq!(
            server
                .refusal("PUT", LOGO, &user, json!({"value": "image"}))
                .await,
            "403 ADMIN_REQUIRED"
        );
        server
            .data(
                "POST",
                OLD_LOGO,
                &admin,
                json!({"value": "synthetic image"}),
            )
            .await;
        assert_eq!(
            server.data("GET", LOGO, &user, Value::Null).await,
            json!({"value": "synthetic image"})
        );
        assert_eq!(
            server
                .refusal("PUT", LOGO, &admin, json!({"value": false}))
                .await,
            "400 SETTING_VALIDATION"
        );
        assert_eq!(
            server.data("PUT", LOGO, &admin, json!({"value": ""})).await,
            json!({"value": ""})
        );
        assert_eq!(
            server.call("DELETE", OLD_LOGO, &admin, Value::Null).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            server.data("GET", LOGO, &user, Value::Null).await["value"],
            Value::Null
        );
        assert_eq!(
            server
                .refusal("PUT", "/api/v1/settings/custom", &admin, json!({}))
                .await,
            "400 SETTING_VALIDATION"
        );
        server
            .data("POST", "/settings/custom", &admin, json!({"value": "42"}))
            .await;
        assert_eq!(
            server
                .data("GET", "/settings/custom", &admin, Value::Null)
                .await,
            json!({"key": "custom", "value": 42})
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn credentials_of_ai_settings_stay_on_the_server() {
        const PATH: &str = "/api/v1/settings/aiLlmConnection";
        let ai = AiServer::start(&[], &[]).await;
        let connection = |endpoint: &str, key: Value| {
            let mut value = json!({"provider": "custom", "model": "m", "endpointUrl": endpoint});
            if !key.is_null() {
                value["apiKey"] = key;
            }
            value
        };
        let one = "https://one.example.test";
        ai.save("aiLlmConnection", connection(one, "synthetic-key".into()))
            .await;
        let stored = ai.stored("aiLlmConnection").await;
        assert!(stored.contains("\"apiKeyEncrypted\":\"v1:"), "{stored}");
        assert!(!stored.contains("synthetic-key"));
        let mut shown = connection(one, Value::Null);
        shown["apiKeyConfigured"] = true.into();
        assert_eq!(ai.get(PATH).await["value"], shown);

        // The page sends back what it was shown, or an empty key.
        let sealed = |raw: &str| {
            let value: Value = serde_json::from_str(raw).unwrap();
            value["apiKeyEncrypted"].clone()
        };
        ai.save("aiLlmConnection", shown).await;
        ai.save("aiLlmConnection", connection(one, "".into())).await;
        let kept = ai.stored("aiLlmConnection").await;
        assert_eq!(sealed(&kept), sealed(&stored));
        // Another server must not get the key.
        let two = connection("https://two.example.test", "".into());
        ai.save("aiLlmConnection", two.clone()).await;
        assert_eq!(ai.get(PATH).await["value"]["apiKeyConfigured"], Value::Null);
        assert_eq!(sealed(&ai.stored("aiLlmConnection").await), Value::Null);

        // A row of Bun has the key as it is.
        ai.execute(
            r#"UPDATE public.settings SET key = 'aiConnectors', value =
               '[{"type":"sentry","url":"https://s.example.test","authToken":"synthetic-token"}]'"#,
        )
        .await;
        let connectors = ai.get("/api/v1/settings/aiConnectors").await;
        assert!(!connectors.to_string().contains("synthetic-token"));
        assert_eq!(connectors["value"][0]["authTokenConfigured"], true);
        ai.save("aiConnectors", connectors["value"].clone()).await;
        let stored = ai.stored("aiConnectors").await;
        assert!(stored.contains("authTokenEncrypted") && !stored.contains("synthetic-token"));

        for value in [json!("text"), json!([1]), json!({"apiKey": 1})] {
            let body = json!({"value": value});
            let refused = ai.server.refusal("POST", PATH, &ai.admin, body).await;
            assert_eq!(refused, "400 SETTING_VALIDATION");
        }
        ai.save("aiLlmConnection", Value::Null).await;
        assert_eq!(ai.get(PATH).await["value"], Value::Null);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn without_an_encryption_key_no_credentials_are_saved() {
        const PATH: &str = "/api/v1/settings/aiLlmConnection";
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let mut value = json!({"provider": "openai", "model": "m", "apiKey": "synthetic-key"});
        let refused = server
            .refusal("POST", PATH, &admin, json!({"value": value}))
            .await;
        assert_eq!(refused, "503 AI_ENCRYPTION_KEY_REQUIRED");
        value["apiKey"] = "".into();
        server
            .data("POST", PATH, &admin, json!({"value": value}))
            .await;
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_page_shows_and_changes_the_repositories_that_are_indexed() {
        let ai = AiServer::start(&[], &[]).await;
        let path = "/api/v1/settings/aiAnalysisRepositories";
        let web = json!({"id": "web", "url": "https://git.example.test/web"});
        // What the settings page wrote long ago, and what counts since.
        let old = json!([{"id": "old", "localPath": "/gone/src"}]);
        ai.save("aiAnalysisRepositories", old).await;
        let mut with_token = web.clone();
        with_token["authType"] = "token".into();
        with_token["authToken"] = "synthetic-token".into();
        ai.save(
            "aiAnalysisRepositories?projectId=default",
            json!([with_token]),
        )
        .await;

        let shown = ai.get(path).await["value"].clone();
        assert_eq!(shown[0]["id"], "web", "{shown}");
        assert_eq!(shown[0]["authTokenConfigured"], true);

        // Saving what was shown keeps the credential, in both settings.
        ai.save("aiAnalysisRepositories", shown).await;
        for key in ["aiAnalysisRepositories", SYSTEM_REPOSITORIES] {
            let stored = ai.stored(key).await;
            assert!(stored.contains("authTokenEncrypted"), "{key}: {stored}");
        }

        // An emptied list stays empty.
        ai.save("aiAnalysisRepositories", json!([])).await;
        assert_eq!(ai.get(path).await["value"], json!([]));
        assert_eq!(ai.stored(SYSTEM_REPOSITORIES).await, "[]");
    }
}
