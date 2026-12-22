//! Projects and their lifecycle.
//!
//! Two notions of "default" exist. The project with the id `default` is the
//! system project: it always exists and cannot be archived or deleted. The
//! `isDefault` flag marks the one project the UI opens first; an administrator
//! can move it to any active project.

use crate::{
    project_reads,
    project_writes::{self, ArchiveOutcome, CreateProject},
    server::{
        auth::{
            AdminUser, CurrentUser, admin_required, confirm_admin,
            project::{self, DEFAULT_PROJECT_ID, ProjectGrant, ProjectRole},
        },
        db::Connection,
        error::HttpError,
        http::{JsonBody, Reply, ok},
        routes::Routes,
        state::ServerState,
        storage::{self, ObjectLocation},
        timestamps,
        validation::{check, query},
    },
};
use axum::{
    extract::{Path, State},
    http::Uri,
};
use serde_json::{Value, json};
use tokio_postgres::{GenericClient, Transaction, error::SqlState};
use uuid::Uuid;

const PROJECTS: &str = "/api/v1/projects";
const PROJECT: &str = "/api/v1/projects/{projectId}";
const TIMESTAMPS: &[&str] = &["createdAt", "updatedAt"];
/// `project.name` and `project.key` are `varchar(120)`.
const NAME_LENGTH: usize = 120;

pub fn routes() -> Routes {
    Routes::default()
        .get("/api/v1/projects/contract", contract)
        .get(PROJECTS, list)
        .post(PROJECTS, create)
        .patch(PROJECT, update)
        .delete(PROJECT, remove)
}

fn invalid(message: &'static str) -> HttpError {
    HttpError::bad_request("PROJECT_VALIDATION", message)
}

fn key_busy() -> HttpError {
    HttpError::conflict("PROJECT_KEY_BUSY", "Unable to allocate a project key")
}

async fn contract(_: CurrentUser) -> Reply {
    ok(json!({
        "defaultProject": {
            "canArchive": false,
            "canDelete": false,
            "id": DEFAULT_PROJECT_ID,
            "isArchived": false,
        },
        "lifecycle": ["active", "archived"],
        "operations": ["list", "create", "update", "archive", "delete"],
    }))
}

/// Lists the projects of the caller: the default first, then by name, unless
/// the query asks for another order. Archived ones are for administrators.
async fn list(
    State(state): State<ServerState>,
    user: CurrentUser,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let (include_archived, sort_by, sort_order) = check(
        &query(&uri),
        "PROJECT_VALIDATION",
        "Invalid projects query",
        |fields| {
            (
                fields.query_flag("includeArchived").unwrap_or(false),
                fields.one_of("sortBy", &["createdAt", "name", "updatedAt"]),
                fields.one_of("sortOrder", &["asc", "desc"]),
            )
        },
    )?;
    let projects =
        project_reads::fetch_projects(&*state.db().await?, user.id, include_archived).await?;
    let mut projects = timestamps::publish(projects, TIMESTAMPS);
    if let (Some(items), true) = (
        projects.as_array_mut(),
        sort_by.is_some() || sort_order.is_some(),
    ) {
        let field = sort_by.unwrap_or("updatedAt");
        items.sort_by(|a, b| a[field].as_str().cmp(&b[field].as_str()));
        if sort_order != Some("asc") {
            items.reverse();
        }
    }
    Ok(ok(projects))
}

async fn create(
    State(state): State<ServerState>,
    AdminUser(admin): AdminUser,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let changes = Changes::read(&body, true)?;
    let name = changes.name.unwrap_or_default();
    let request = CreateProject {
        actor_id: admin.id,
        id: Uuid::new_v4().to_string(),
        key: changes.key.unwrap_or_else(|| name.clone()),
        name,
        description: changes.description.flatten(),
        is_default: changes.is_default.unwrap_or(false),
    };
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    project_writes::lock_projects(&transaction).await?;
    confirm_admin(&transaction, &admin).await?;
    if !project_writes::insert_project(&transaction, &request).await? {
        return Err(key_busy());
    }
    let project = read(&*transaction, &request.id).await?;
    transaction.commit().await?;
    Ok(ok(project))
}

/// The fields of a create or update request.
struct Changes {
    name: Option<String>,
    key: Option<String>,
    /// `Some(None)` clears the description.
    description: Option<Option<String>>,
    is_default: Option<bool>,
    is_archived: Option<bool>,
}

impl Changes {
    fn read(body: &Value, create: bool) -> Result<Self, HttpError> {
        check(
            body,
            "PROJECT_VALIDATION",
            "Invalid project payload",
            |fields| {
                let description = fields.text("description").trim().column(100_000).optional();
                let is_archived = if create {
                    None
                } else {
                    fields.boolean("isArchived")
                };
                let is_default = fields.boolean("isDefault");
                let key = fields.text("key").trim().min(1).column(NAME_LENGTH);
                let key = key.optional();
                let name = fields.text("name").trim().min(1).column(NAME_LENGTH);
                Self {
                    name: if create {
                        Some(name.required())
                    } else {
                        name.optional()
                    },
                    key,
                    description: description.map(|text| (!text.is_empty()).then_some(text)),
                    is_default,
                    is_archived,
                }
            },
        )
    }

    /// Whether the role allows these changes.
    fn permit(&self, grant: &ProjectGrant) -> Result<(), HttpError> {
        grant.require(ProjectRole::Maintainer)?;
        // Archiving here needs the same role as archiving with DELETE.
        if self.is_archived.is_some() {
            grant.require(ProjectRole::Owner)?;
        }
        // The default project is a setting of the whole installation.
        if self.is_default.is_some() && !grant.admin {
            return Err(admin_required());
        }
        Ok(())
    }
}

async fn update(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(project_id): Path<String>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let grant = project::grant(&state, &user, &project_id).await?;
    grant.require(ProjectRole::Maintainer)?;
    let changes = Changes::read(&body, false)?;
    changes.permit(&grant)?;

    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    project_writes::lock_projects(&transaction).await?;
    let grant = project::confirm(&transaction, &user, &grant.project_id).await?;
    changes.permit(&grant)?;
    apply(&transaction, &grant.project_id, &changes).await?;
    let project = read(&*transaction, &grant.project_id).await?;
    transaction.commit().await?;
    Ok(ok(project))
}

/// Writes the changes. The caller holds the locks of
/// [`project_writes::lock_projects`] and [`project::confirm`].
async fn apply(
    transaction: &Transaction<'_>,
    id: &str,
    changes: &Changes,
) -> Result<(), HttpError> {
    let row = transaction
        .query_opt(
            r#"SELECT "isDefault", "isArchived", key FROM public.project WHERE id = $1"#,
            &[&id],
        )
        .await?
        .ok_or_else(project::not_found)?;
    let (was_default, was_archived): (bool, bool) = (row.get(0), row.get(1));

    // The system project is the fallback, so it only loses the flag to another.
    let is_default = if id == DEFAULT_PROJECT_ID && was_default {
        true
    } else {
        changes.is_default.unwrap_or(was_default)
    };
    // An archived project accepts nothing until the same request restores it.
    if was_archived && changes.is_archived != Some(false) {
        return Err(project::archived());
    }
    let is_archived = changes.is_archived.unwrap_or(false);
    if is_archived && (is_default || id == DEFAULT_PROJECT_ID) {
        return Err(invalid("Default project cannot be archived"));
    }
    let key = match &changes.key {
        Some(key) => {
            let base = project_writes::slugify_project_key(key);
            project_writes::free_key(transaction, id, &base)
                .await?
                .ok_or_else(key_busy)?
        }
        None => row.get(2),
    };

    let clears_description = changes.description == Some(None);
    let description = changes.description.as_ref().and_then(Option::as_ref);
    transaction
        .execute(
            r#"
        WITH next AS (
            SELECT id, COALESCE($2, name) AS name, $3::varchar AS key,
                CASE WHEN $5 THEN NULL ELSE COALESCE($4, description) END AS description,
                $6::boolean AS is_archived
            FROM public.project WHERE id = $1
        )
        UPDATE public.project AS project
        SET name = next.name, key = next.key, description = next.description,
            "isArchived" = next.is_archived, "updatedAt" = now()
        FROM next
        WHERE project.id = next.id
          AND (project.name, project.key, project.description, project."isArchived")
              IS DISTINCT FROM (next.name, next.key, next.description, next.is_archived)
    "#,
            &[
                &id,
                &changes.name,
                &key,
                &description,
                &clears_description,
                &is_archived,
            ],
        )
        .await
        .map_err(|error| match error.code() {
            Some(&SqlState::UNIQUE_VIOLATION) => key_busy(),
            _ => error.into(),
        })?;

    if is_default != was_default {
        // Exactly one project keeps the flag.
        let holder = if is_default { id } else { DEFAULT_PROJECT_ID };
        project_writes::move_default(transaction, holder).await?;
    }
    Ok(())
}

async fn read(client: &impl GenericClient, id: &str) -> Result<Value, HttpError> {
    let row = client
        .query_opt(
            r#"
        SELECT json_build_object('id', id, 'name', name, 'key', key, 'description', description,
            'isDefault', "isDefault", 'isArchived', "isArchived",
            'createdAt', "createdAt", 'updatedAt', "updatedAt")
        FROM public.project WHERE id = $1
    "#,
            &[&id],
        )
        .await?
        .ok_or_else(project::not_found)?;
    Ok(timestamps::publish(row.get(0), TIMESTAMPS))
}

/// Archives the project, or deletes it with all its data when the query has
/// `hardDelete` or `permanent`.
async fn remove(
    State(state): State<ServerState>,
    user: CurrentUser,
    Path(project_id): Path<String>,
    uri: Uri,
) -> Result<Reply, HttpError> {
    let permanent = check(
        &query(&uri),
        "PROJECT_VALIDATION",
        "Invalid delete query",
        |fields| {
            let hard_delete = fields.query_flag("hardDelete").unwrap_or(false);
            fields.query_flag("permanent").unwrap_or(false) || hard_delete
        },
    )?;
    let grant = project::grant(&state, &user, &project_id).await?;
    grant.require(ProjectRole::Owner)?;
    let mut db: Connection = state.db().await?;
    let transaction = db.transaction().await?;
    let grant = project::confirm(&transaction, &user, &grant.project_id).await?;
    grant.require(ProjectRole::Owner)?;
    let id = grant.project_id;
    if permanent {
        let (project, objects) = delete_permanently(&transaction, &id).await?;
        transaction.commit().await?;
        // Only now no row needs them. A failed or unanswered commit keeps them.
        storage::discard(&state, objects);
        return Ok(ok(project));
    }

    let cannot_archive = || invalid("Default project cannot be archived");
    if id == DEFAULT_PROJECT_ID {
        return Err(cannot_archive());
    }
    match project_writes::archive(&*transaction, &id, user.id).await? {
        ArchiveOutcome::Archived(project) => {
            transaction.commit().await?;
            Ok(ok(timestamps::publish(project, TIMESTAMPS)))
        }
        ArchiveOutcome::NotFound => Err(project::not_found()),
        ArchiveOutcome::Forbidden => Err(project::forbidden()),
        ArchiveOutcome::IsDefault => Err(cannot_archive()),
        ArchiveOutcome::AlreadyArchived => Err(project::archived()),
        ArchiveOutcome::Unchanged => Err(HttpError::internal("the project was not archived")),
    }
}

/// Rows that belong to a project but have no cascading foreign key to it.
/// Results, steps and attachments follow `test_run`; memberships and AI index
/// jobs follow `project`. A new project-scoped table must cascade or be here.
const DELETE_PROJECT_DATA: &[&str] = &[
    r#"DELETE FROM public.notification_delivery WHERE "projectId" = $1"#,
    r#"DELETE FROM public.test_rerun_job WHERE "projectId" = $1"#,
    r#"DELETE FROM public.test_case_id_registry WHERE "projectId" = $1"#,
    r#"DELETE FROM public.test_case_id_sequence WHERE "projectId" = $1"#,
    r#"DELETE FROM public.kb_article WHERE "projectId" = $1"#,
    r#"DELETE FROM public.ai_analysis_chat_message
       WHERE "testRunId" IN (SELECT id FROM public.test_run WHERE "projectId" = $1)"#,
    r#"DELETE FROM public.ai_analysis_result
       WHERE "testRunId" IN (SELECT id FROM public.test_run WHERE "projectId" = $1)"#,
    r#"DELETE FROM public.test_run WHERE "projectId" = $1"#,
    // Settings are `<name>:<project>`, dashboards are `dashboards:<project>:<user>`.
    r#"DELETE FROM public.settings
       WHERE starts_with(key, 'dashboards:' || $1 || ':')
          OR (right(key, length($1) + 1) = ':' || $1 AND NOT starts_with(key, 'dashboards:'))"#,
    r#"DELETE FROM public.project WHERE id = $1"#,
];

/// Deletes a project that [`project::confirm`] has locked. Returns it and the
/// stored objects that are to be deleted after the commit.
async fn delete_permanently(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<(Value, Vec<ObjectLocation>), HttpError> {
    let project = read(transaction, id).await?;
    if project["isDefault"] == true || id == DEFAULT_PROJECT_ID {
        return Err(invalid("Default project cannot be deleted"));
    }
    let runs: Vec<i32> = transaction
        .query(
            r#"SELECT id FROM public.test_run WHERE "projectId" = $1"#,
            &[&id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let objects = storage::objects_of_runs(transaction, &runs).await?;
    for statement in DELETE_PROJECT_DATA {
        transaction.execute(*statement, &[&id]).await?;
    }
    Ok((project, objects))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestServer;

    #[test]
    fn an_empty_description_clears_it() {
        let read = |body: Value| Changes::read(&body, false).unwrap();
        assert_eq!(read(json!({})).description, None);
        assert_eq!(read(json!({"description": "  "})).description, Some(None));
        assert_eq!(
            read(json!({"description": " x "})).description,
            Some(Some("x".into()))
        );
    }

    #[test]
    fn only_creation_requires_a_name() {
        assert!(Changes::read(&json!({}), true).is_err());
        assert!(Changes::read(&json!({}), false).is_ok());
        assert!(Changes::read(&json!({"name": "n".repeat(121)}), true).is_err());
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_project_is_archived_restored_and_deleted_with_its_data() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let project = server
            .data("POST", PROJECTS, &admin, json!({"name": "Shop"}))
            .await;
        let id = project["id"].as_str().unwrap();
        let path = format!("{PROJECTS}/{id}");
        let db = server.database.db().await;
        db.batch_execute(&format!(
            r#"
            INSERT INTO public.test_run (name, "projectId") VALUES ('run', '{id}');
            INSERT INTO public.test_result (name, "startTime", "endTime", "testRunId")
                SELECT 'case', now(), now(), id FROM public.test_run;
            INSERT INTO public.test_attachment (name, source, type, "testResultId")
                SELECT 'log', 'log.txt', 'text/plain', id FROM public.test_result;
            INSERT INTO public.kb_article ("projectId", slug, title, content, category)
                VALUES ('{id}', 'a', 'A', 'a', 'x');
            INSERT INTO public.settings (key, value)
                VALUES ('notifications:rules:{id}', '[]'), ('dashboards:{id}:1', '[]'), ('other', '1');
        "#
        ))
        .await
        .unwrap();

        let archived = server.data("DELETE", &path, &admin, Value::Null).await;
        assert_eq!(archived["isArchived"], true);
        let restored = server
            .data("PATCH", &path, &admin, json!({"isArchived": false}))
            .await;
        assert_eq!(restored["isArchived"], false);
        server.data("DELETE", &path, &admin, Value::Null).await;
        let permanent = format!("{path}?hardDelete=true");
        server.data("DELETE", &permanent, &admin, Value::Null).await;
        let refused = server
            .refusal("DELETE", &permanent, &admin, Value::Null)
            .await;
        assert_eq!(refused, "404 PROJECT_NOT_FOUND");
        for (table, left) in [
            ("test_run", 0),
            ("test_result", 0),
            ("test_attachment", 0),
            ("kb_article", 0),
            ("settings", 1),
        ] {
            let sql = format!("SELECT count(*) FROM public.{table}");
            let count: i64 = db.query_one(&sql, &[]).await.unwrap().get(0);
            assert_eq!(count, left, "{table}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_default_project_can_move_and_the_system_project_stays() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let project = server
            .data("POST", PROJECTS, &admin, json!({"name": "Shop"}))
            .await;
        let path = format!("{PROJECTS}/{}", project["id"].as_str().unwrap());
        server
            .data("PATCH", &path, &admin, json!({"isDefault": true}))
            .await;
        let list = server.data("GET", PROJECTS, &admin, Value::Null).await;
        let defaults: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .filter(|project| project["isDefault"] == true)
            .map(|project| &project["name"])
            .collect();
        assert_eq!(defaults, ["Shop"]);
        for path in [&path, &format!("{PROJECTS}/{DEFAULT_PROJECT_ID}")] {
            let refused = server.refusal("DELETE", path, &admin, Value::Null).await;
            assert_eq!(refused, "400 PROJECT_VALIDATION");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_withdrawn_role_stops_a_started_write() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let (user_id, user) = server.user(&admin, "user@example.test").await;
        let project = server
            .data("POST", PROJECTS, &admin, json!({"name": "Shop"}))
            .await;
        let id = project["id"].as_str().unwrap();
        let path = format!("{PROJECTS}/{id}");
        let permanent = format!("{path}?hardDelete=true");
        let owner = json!({"userId": user_id, "projectRole": "owner"});
        let withdraw =
            format!(r#"DELETE FROM public.project_membership WHERE "userId" = {user_id}"#);
        for (method, path, body) in [
            ("PATCH", &path, json!({"name": "Changed"})),
            ("DELETE", &path, Value::Null),
            ("DELETE", &permanent, Value::Null),
        ] {
            let members = format!("{PROJECTS}/{id}/members");
            server.data("POST", &members, &admin, owner.clone()).await;
            let refused = server
                .refusal_after(&withdraw, method, path, &user, body)
                .await;
            assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{method} {path}");
        }

        let db = server.database.db().await;
        let role = |role: &str| {
            format!(r#"UPDATE public."user" SET role = '{role}' WHERE id = {user_id}"#)
        };
        for (method, path, body, expected) in [
            (
                "POST",
                PROJECTS,
                json!({"name": "New"}),
                "403 ADMIN_REQUIRED",
            ),
            (
                "PATCH",
                path.as_str(),
                json!({"isDefault": true}),
                "403 PROJECT_FORBIDDEN",
            ),
        ] {
            db.batch_execute(&role("admin")).await.unwrap();
            let refused = server
                .refusal_after(&role("user"), method, path, &user, body)
                .await;
            assert_eq!(refused, expected, "{method}");
        }

        let list = server.data("GET", PROJECTS, &admin, Value::Null).await;
        let names: Vec<_> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|project| (&project["name"], &project["isDefault"]))
            .collect();
        let expected = [
            (&json!("Default Project"), &json!(true)),
            (&json!("Shop"), &json!(false)),
        ];
        assert_eq!(names, expected);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn projects_created_at_once_leave_one_default() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let mut db = server.database.db().await;
        // Both requests start before either of them can write.
        let open = db.transaction().await.unwrap();
        project_writes::lock_projects(&open).await.unwrap();
        let body = json!({"name": "Shop", "isDefault": true});
        let (one, two, ()) = tokio::join!(
            server.data("POST", PROJECTS, &admin, body.clone()),
            server.data("POST", PROJECTS, &admin, body.clone()),
            async {
                server.database.wait_for_blocked(2).await;
                open.commit().await.unwrap();
            }
        );
        let mut keys = [&one["key"], &two["key"]].map(|key| key.as_str().unwrap());
        keys.sort_unstable();
        assert_eq!(keys, ["shop", "shop-1"]);
        let list = server.data("GET", PROJECTS, &admin, Value::Null).await;
        let defaults = list
            .as_array()
            .unwrap()
            .iter()
            .filter(|project| project["isDefault"] == true);
        assert_eq!(defaults.count(), 1, "{list}");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_key_without_room_for_a_suffix_is_busy() {
        let server = TestServer::start().await;
        let admin = server.admin().await;
        let longest = json!({"name": "n".repeat(NAME_LENGTH)});
        let first = server.data("POST", PROJECTS, &admin, longest.clone()).await;
        assert_eq!(first["key"], longest["name"]);
        let refused = server
            .refusal("POST", PROJECTS, &admin, longest.clone())
            .await;
        assert_eq!(refused, "409 PROJECT_KEY_BUSY");
        let other = server
            .data("POST", PROJECTS, &admin, json!({"name": "Other"}))
            .await;
        let path = format!("{PROJECTS}/{}", other["id"].as_str().unwrap());
        let refused = server
            .refusal("PATCH", &path, &admin, json!({"key": longest["name"]}))
            .await;
        assert_eq!(refused, "409 PROJECT_KEY_BUSY");
        // Lowercase of this letter is two characters, so the key gets longer.
        let refused = server
            .refusal(
                "POST",
                PROJECTS,
                &admin,
                json!({"name": "\u{130}".repeat(NAME_LENGTH)}),
            )
            .await;
        assert_eq!(refused, "409 PROJECT_KEY_BUSY");
    }
}
