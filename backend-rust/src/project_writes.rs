use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use tokio::sync::Mutex;
use tokio_postgres::{Client, Error, GenericClient, Transaction};

/// `project.key` is `varchar(120)`.
const KEY_LENGTH: usize = 120;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateProject {
    pub(crate) actor_id: i32,
    pub(crate) id: String,
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) is_default: bool,
}

pub(super) async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateProject>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let mut writer = transaction_writer(&state)?.lock().await;
    let transaction = writer.transaction().await.map_err(write_failed)?;
    lock_projects(&transaction).await.map_err(write_failed)?;
    let admin: bool = transaction
        .query_one(
            r#"SELECT EXISTS (SELECT 1 FROM public."user" WHERE id = $1 AND role = 'admin')"#,
            &[&request.actor_id],
        )
        .await
        .map_err(write_failed)?
        .get(0);
    if !admin {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "ADMIN_REQUIRED",
            "Administrator access required".into(),
        ));
    }
    if !insert_project(&transaction, &request)
        .await
        .map_err(write_failed)?
    {
        return Err(key_busy());
    }
    transaction.commit().await.map_err(write_failed)?;
    Ok(Json(json!({"id": request.id})))
}

/// The connection for writes of several statements. The other one is shared by
/// concurrent requests, so a transaction there would take in their statements.
fn transaction_writer(state: &AppState) -> Result<&Mutex<Client>, ApiError> {
    state.transaction_writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })
}

fn key_busy() -> ApiError {
    ApiError(
        StatusCode::CONFLICT,
        "PROJECT_KEY_BUSY",
        "Unable to allocate a project key".into(),
    )
}

/// Serializes the choice of project keys and of the default project.
///
/// The lock is a statement of its own on purpose. A statement reads the data as
/// of its start, so one that takes the lock itself does not see what the
/// previous holder wrote. Take the lock before any row lock.
pub(crate) async fn lock_projects(transaction: &Transaction<'_>) -> Result<(), Error> {
    transaction
        .execute(
            "SELECT pg_advisory_xact_lock(6924751820119534001::bigint)",
            &[],
        )
        .await?;
    Ok(())
}

/// The first unused key: `base`, `base-1`, `base-2`, … `None` when it does not
/// fit into the column. Keys of the project `id` itself count as unused.
pub(crate) async fn free_key(
    client: &impl GenericClient,
    id: &str,
    base: &str,
) -> Result<Option<String>, Error> {
    let taken: HashSet<String> = client
        .query(
            r#"
        SELECT key FROM public.project
        WHERE id <> $2 AND (key = $1 OR starts_with(key, $1 || '-'))
    "#,
            &[&base, &id],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut key = base.to_owned();
    let mut suffix = 1;
    while taken.contains(&key) {
        key = format!("{base}-{suffix}");
        suffix += 1;
    }
    // A slug is ASCII, so bytes are characters.
    Ok((key.len() <= KEY_LENGTH).then_some(key))
}

/// Moves the default flag to the project. The order matters: the database
/// accepts one default project at a time.
pub(crate) async fn move_default(transaction: &Transaction<'_>, id: &str) -> Result<(), Error> {
    transaction
        .execute(
            r#"
        UPDATE public.project SET "isDefault" = false, "updatedAt" = now()
        WHERE "isDefault" AND id <> $1
    "#,
            &[&id],
        )
        .await?;
    transaction
        .execute(
            r#"
        UPDATE public.project SET "isDefault" = true, "updatedAt" = now()
        WHERE id = $1 AND NOT "isDefault"
    "#,
            &[&id],
        )
        .await?;
    Ok(())
}

/// Creates a project under the first free key derived from the requested one.
/// Returns `false` when there is no such key. The caller checks the rights and
/// holds the lock of [`lock_projects`].
pub(crate) async fn insert_project(
    transaction: &Transaction<'_>,
    request: &CreateProject,
) -> Result<bool, Error> {
    let base_key = slugify_project_key(&request.key);
    // The lock does not stop the Bun backend, so another project can still take
    // the key between the two statements.
    for _ in 0..8 {
        let Some(key) = free_key(transaction, &request.id, &base_key).await? else {
            return Ok(false);
        };
        let inserted = transaction
            .execute(
                r#"
            INSERT INTO public.project (id, key, name, description, "isDefault", "isArchived")
            VALUES ($1, $2, $3, $4, false, false)
            ON CONFLICT (key) DO NOTHING
        "#,
                &[&request.id, &key, &request.name, &request.description],
            )
            .await?;
        if inserted == 1 {
            if request.is_default {
                move_default(transaction, &request.id).await?;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

fn write_failed(_: tokio_postgres::Error) -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "PROJECT_CREATE_FAILED",
        "Unable to create project".into(),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UpdateDetails {
    actor_id: i32,
    key: Option<String>,
    name: Option<String>,
    description: Option<String>,
    update_description: bool,
}

pub(super) async fn update_details(
    State(state): State<AppState>,
    axum::extract::Path(project): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<UpdateDetails>,
) -> Result<StatusCode, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let writer = state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    if request.key.is_some() {
        return update_project_key(writer, &project, &request).await;
    }
    let row = writer
        .query_one(
            r#"
        WITH allowed AS MATERIALIZED (
            SELECT target.id FROM public.project AS target
            CROSS JOIN public."user" AS account
            WHERE target.id = $1 AND NOT target."isDefault" AND NOT target."isArchived"
              AND account.id = $2 AND (account.role = 'admin' OR EXISTS (
                  SELECT 1 FROM public.project_membership AS member
                  WHERE member."projectId" = target.id AND member."userId" = account.id
                    AND member."projectRole" IN ('owner', 'maintainer')
              ))
            FOR UPDATE OF target
        ), changed AS (
            UPDATE public.project AS target
            SET name = COALESCE($3, name), description = CASE WHEN $5 THEN $4 ELSE description END,
                "updatedAt" = now()
            FROM allowed
            WHERE target.id = allowed.id AND (
                ($3::text IS NOT NULL AND target.name IS DISTINCT FROM $3)
                OR ($5 AND target.description IS DISTINCT FROM $4::text)
            )
            RETURNING target.id
        )
        SELECT EXISTS (SELECT 1 FROM allowed)
    "#,
            &[
                &project,
                &request.actor_id,
                &request.name,
                &request.description,
                &request.update_description,
            ],
        )
        .await
        .map_err(|_| details_write_failed())?;
    if !row.get::<_, bool>(0) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "PROJECT_FORBIDDEN",
            "Project access denied".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SetProjectDefault {
    actor_id: i32,
    is_default: bool,
}

pub(super) async fn set_project_default(
    State(state): State<AppState>,
    axum::extract::Path(project): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<SetProjectDefault>,
) -> Result<StatusCode, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let failed = |_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PROJECT_DEFAULT_WRITE_FAILED",
            "Unable to change the default project".into(),
        )
    };
    let mut writer = transaction_writer(&state)?.lock().await;
    let transaction = writer.transaction().await.map_err(failed)?;
    lock_projects(&transaction).await.map_err(failed)?;
    let exists: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM public.project WHERE id = $1)",
            &[&project],
        )
        .await
        .map_err(failed)?
        .get(0);
    if !exists {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "PROJECT_NOT_FOUND",
            "Project not found".into(),
        ));
    }
    let allowed = transaction
        .query_opt(
            r#"
        SELECT target.id FROM public.project AS target
        CROSS JOIN public."user" AS account
        WHERE target.id = $1 AND NOT target."isArchived"
          AND account.id = $2 AND (account.role = 'admin' OR EXISTS (
              SELECT 1 FROM public.project_membership AS member
              WHERE member."projectId" = target.id AND member."userId" = account.id
                AND member."projectRole" IN ('owner', 'maintainer')
          ))
        FOR UPDATE OF target
    "#,
            &[&project, &request.actor_id],
        )
        .await
        .map_err(failed)?;
    if allowed.is_none() {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "PROJECT_FORBIDDEN",
            "Project access denied".into(),
        ));
    }
    if request.is_default {
        move_default(&transaction, &project).await.map_err(failed)?;
    } else {
        transaction
            .execute(
                r#"
            UPDATE public.project SET "isDefault" = false, "updatedAt" = now()
            WHERE id = $1 AND "isDefault"
        "#,
                &[&project],
            )
            .await
            .map_err(failed)?;
    }
    transaction.commit().await.map_err(failed)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn slugify_project_key(value: &str) -> String {
    let mut key = String::new();
    let mut separator_pending = false;
    for character in value.trim().to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if separator_pending && !key.is_empty() {
                key.push('-');
            }
            key.push(character);
            separator_pending = false;
        } else if !key.is_empty() {
            separator_pending = true;
        }
    }
    if key.is_empty() {
        "project".into()
    } else {
        key
    }
}

fn details_write_failed() -> ApiError {
    ApiError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "PROJECT_DETAILS_WRITE_FAILED",
        "Unable to update project".into(),
    )
}

async fn update_project_key(
    writer: &tokio_postgres::Client,
    project: &str,
    request: &UpdateDetails,
) -> Result<StatusCode, ApiError> {
    let base_key = slugify_project_key(request.key.as_deref().unwrap_or_default());
    for _ in 0..8 {
        let allowed = writer
            .query_one(
                r#"
            SELECT EXISTS (
                SELECT 1 FROM public.project AS target
                CROSS JOIN public."user" AS account
                WHERE target.id = $1 AND NOT target."isDefault" AND NOT target."isArchived"
                  AND account.id = $2 AND (account.role = 'admin' OR EXISTS (
                      SELECT 1 FROM public.project_membership AS member
                      WHERE member."projectId" = target.id AND member."userId" = account.id
                        AND member."projectRole" IN ('owner', 'maintainer')
                  ))
            )
        "#,
                &[&project, &request.actor_id],
            )
            .await
            .map_err(|_| details_write_failed())?;
        if !allowed.get::<_, bool>(0) {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "PROJECT_FORBIDDEN",
                "Project access denied".into(),
            ));
        }

        let Some(candidate) = free_key(writer, project, &base_key)
            .await
            .map_err(|_| details_write_failed())?
        else {
            return Err(key_busy());
        };

        let updated = writer
            .query_one(
                r#"
            WITH allowed AS MATERIALIZED (
                SELECT target.id FROM public.project AS target
                CROSS JOIN public."user" AS account
                WHERE target.id = $1 AND NOT target."isDefault" AND NOT target."isArchived"
                  AND account.id = $2 AND (account.role = 'admin' OR EXISTS (
                      SELECT 1 FROM public.project_membership AS member
                      WHERE member."projectId" = target.id AND member."userId" = account.id
                        AND member."projectRole" IN ('owner', 'maintainer')
                  ))
                FOR UPDATE OF target
            ), changed AS (
                UPDATE public.project AS target
                SET key = $3, name = COALESCE($4, name),
                    description = CASE WHEN $6 THEN $5 ELSE description END,
                    "updatedAt" = now()
                FROM allowed
                WHERE target.id = allowed.id
                  AND NOT EXISTS (
                      SELECT 1 FROM public.project AS existing
                      WHERE existing.key = $3 AND existing.id <> target.id
                  )
                  AND (
                      target.key IS DISTINCT FROM $3
                      OR ($4::text IS NOT NULL AND target.name IS DISTINCT FROM $4)
                      OR ($6 AND target.description IS DISTINCT FROM $5::text)
                  )
                RETURNING target.id
            )
            SELECT EXISTS (SELECT 1 FROM allowed),
                EXISTS (SELECT 1 FROM changed),
                EXISTS (
                    SELECT 1 FROM public.project AS existing
                    WHERE existing.key = $3 AND existing.id <> $1
                )
        "#,
                &[
                    &project,
                    &request.actor_id,
                    &candidate,
                    &request.name,
                    &request.description,
                    &request.update_description,
                ],
            )
            .await;
        match updated {
            Ok(row) => {
                if !row.get::<_, bool>(0) {
                    return Err(ApiError(
                        StatusCode::FORBIDDEN,
                        "PROJECT_FORBIDDEN",
                        "Project access denied".into(),
                    ));
                }
                if !row.get::<_, bool>(2) {
                    return Ok(StatusCode::NO_CONTENT);
                }
            }
            Err(error)
                if error.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) =>
            {
                continue;
            }
            Err(_) => return Err(details_write_failed()),
        }
    }
    Err(key_busy())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ArchiveProject {
    actor_id: i32,
}

pub(super) async fn archive_project(
    State(state): State<AppState>,
    axum::extract::Path(project): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<ArchiveProject>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let writer = state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let failed = || {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PROJECT_ARCHIVE_WRITE_FAILED",
            "Unable to archive project".into(),
        )
    };
    match archive(writer, &project, request.actor_id)
        .await
        .map_err(|_| failed())?
    {
        ArchiveOutcome::Archived(project) => Ok(Json(project)),
        ArchiveOutcome::NotFound => Err(ApiError(
            StatusCode::NOT_FOUND,
            "PROJECT_NOT_FOUND",
            "Project not found".into(),
        )),
        ArchiveOutcome::Forbidden => Err(ApiError(
            StatusCode::FORBIDDEN,
            "PROJECT_FORBIDDEN",
            "Project access denied".into(),
        )),
        ArchiveOutcome::IsDefault => Err(ApiError(
            StatusCode::BAD_REQUEST,
            "PROJECT_VALIDATION",
            "Default project cannot be archived".into(),
        )),
        ArchiveOutcome::AlreadyArchived => Err(ApiError(
            StatusCode::BAD_REQUEST,
            "PROJECT_ARCHIVED",
            "Project is archived".into(),
        )),
        ArchiveOutcome::Unchanged => Err(failed()),
    }
}

pub(crate) enum ArchiveOutcome {
    Archived(Value),
    NotFound,
    Forbidden,
    IsDefault,
    AlreadyArchived,
    Unchanged,
}

/// Archives a project as its owner or a platform administrator.
pub(crate) async fn archive(
    writer: &impl GenericClient,
    project: &str,
    actor_id: i32,
) -> Result<ArchiveOutcome, Error> {
    let row = writer
        .query_one(
            r#"
        WITH allowed AS MATERIALIZED (
            SELECT target.id, target."isDefault", target."isArchived"
            FROM public.project AS target
            CROSS JOIN public."user" AS account
            WHERE target.id = $1 AND account.id = $2
              AND (account.role = 'admin' OR EXISTS (
                  SELECT 1 FROM public.project_membership AS member
                  WHERE member."projectId" = target.id AND member."userId" = account.id
                    AND member."projectRole" = 'owner'
              ))
            FOR UPDATE OF target
        ), changed AS (
            UPDATE public.project AS target
            SET "isArchived" = TRUE, "isDefault" = FALSE, "updatedAt" = now()
            FROM allowed
            WHERE target.id = allowed.id AND NOT allowed."isDefault" AND NOT allowed."isArchived"
            RETURNING target.id, target.name, target.key, target.description,
                target."isDefault", target."isArchived", target."createdAt", target."updatedAt"
        )
        SELECT EXISTS (SELECT 1 FROM public.project WHERE id = $1),
            EXISTS (SELECT 1 FROM allowed),
            COALESCE((SELECT "isDefault" FROM public.project WHERE id = $1), FALSE),
            COALESCE((SELECT "isArchived" FROM public.project WHERE id = $1), FALSE),
            (SELECT json_build_object(
                'id', changed.id, 'name', changed.name, 'key', changed.key,
                'description', changed.description, 'isDefault', changed."isDefault",
                'isArchived', changed."isArchived", 'createdAt', changed."createdAt",
                'updatedAt', changed."updatedAt"
            ) FROM changed) AS project
    "#,
            &[&project, &actor_id],
        )
        .await?;
    Ok(if !row.get::<_, bool>(0) {
        ArchiveOutcome::NotFound
    } else if !row.get::<_, bool>(1) {
        ArchiveOutcome::Forbidden
    } else if row.get::<_, bool>(2) {
        ArchiveOutcome::IsDefault
    } else if row.get::<_, bool>(3) {
        ArchiveOutcome::AlreadyArchived
    } else {
        row.get::<_, Option<Value>>(4)
            .map_or(ArchiveOutcome::Unchanged, ArchiveOutcome::Archived)
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DeleteProjectPermanently {
    actor_id: i32,
}

pub(super) async fn delete_permanently(
    State(state): State<AppState>,
    axum::extract::Path(project): axum::extract::Path<String>,
    headers: HeaderMap,
    Json(request): Json<DeleteProjectPermanently>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let writer = state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let row = writer
        .query_one(
            r#"
        WITH candidate AS MATERIALIZED (
            SELECT target.* FROM public.project AS target
            WHERE target.id = $1
            FOR UPDATE OF target
        ), allowed AS MATERIALIZED (
            SELECT candidate.* FROM candidate
            CROSS JOIN public."user" AS account
            WHERE account.id = $2 AND (account.role = 'admin' OR EXISTS (
                SELECT 1 FROM public.project_membership AS member
                WHERE member."projectId" = candidate.id AND member."userId" = account.id
                  AND member."projectRole" = 'owner'
            ))
        ), deliveries AS (
            DELETE FROM public.notification_delivery AS delivery USING allowed
            WHERE delivery."projectId" = allowed.id AND NOT allowed."isDefault"
            RETURNING 1
        ), runs AS (
            DELETE FROM public.test_run AS run USING allowed
            WHERE run."projectId" = allowed.id AND NOT allowed."isDefault"
              AND (SELECT count(*) FROM deliveries) >= 0
            RETURNING 1
        ), settings AS (
            DELETE FROM public.settings AS setting USING allowed
            WHERE NOT allowed."isDefault"
              AND (SELECT count(*) FROM runs) >= 0
              AND (setting.key LIKE ('dashboards:' || allowed.id || ':%')
                OR setting.key = 'notifications:destinations:' || allowed.id
                OR setting.key = 'notifications:rules:' || allowed.id
                OR setting.key = 'notifications:templates:' || allowed.id)
            RETURNING 1
        ), deleted AS (
            DELETE FROM public.project AS target USING allowed
            WHERE target.id = allowed.id AND NOT allowed."isDefault"
              AND (SELECT count(*) FROM settings) >= 0
            RETURNING target.id
        )
        SELECT EXISTS (SELECT 1 FROM candidate),
            EXISTS (SELECT 1 FROM allowed),
            COALESCE((SELECT "isDefault" FROM allowed), FALSE),
            (SELECT json_build_object(
                'id', allowed.id, 'name', allowed.name, 'key', allowed.key,
                'description', allowed.description, 'isDefault', allowed."isDefault",
                'isArchived', allowed."isArchived", 'createdAt', allowed."createdAt",
                'updatedAt', allowed."updatedAt"
            ) FROM allowed) AS project,
            EXISTS (SELECT 1 FROM deleted)
    "#,
            &[&project, &request.actor_id],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "PROJECT_DELETE_FAILED",
                "Unable to delete project".into(),
            )
        })?;
    if !row.get::<_, bool>(0) {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "PROJECT_NOT_FOUND",
            "Project not found".into(),
        ));
    }
    if !row.get::<_, bool>(1) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "PROJECT_FORBIDDEN",
            "Project access denied".into(),
        ));
    }
    if row.get::<_, bool>(2) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "PROJECT_VALIDATION",
            "Default project cannot be deleted".into(),
        ));
    }
    if !row.get::<_, bool>(4) {
        return Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PROJECT_DELETE_FAILED",
            "Unable to delete project".into(),
        ));
    }
    let project = row.get::<_, Option<Value>>(3).ok_or_else(|| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PROJECT_DELETE_FAILED",
            "Unable to delete project".into(),
        )
    })?;
    Ok(Json(project))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing::TestDatabase;
    use axum::{extract::Path, http::header::AUTHORIZATION};
    use std::{collections::HashMap, sync::Arc};
    use tokio_postgres::NoTls;

    const TOKEN: &str = "synthetic-token-with-32-characters";

    /// The state of the sidecar, as far as writes need it.
    async fn sidecar(database: &TestDatabase) -> AppState {
        let connect = async || {
            let (client, connection) = tokio_postgres::connect(&database.url, NoTls).await.unwrap();
            tokio::spawn(connection);
            client
        };
        let db = connect().await;
        let statement = Arc::new(db.prepare("SELECT 1").await.unwrap());
        AppState {
            db: Arc::new(db),
            writer: Some(Arc::new(connect().await)),
            transaction_writer: Some(Arc::new(Mutex::new(connect().await))),
            run_read_statement: statement.clone(),
            run_stats_statement: statement,
            run_list_statements: Arc::new(HashMap::new()),
            read_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            token: Arc::from(TOKEN),
            session_policy: None,
            session_signing_enabled: false,
            index_job_leases_enabled: false,
            index_job_terminal_enabled: false,
            index_catalog_pair_enabled: false,
        }
    }

    fn headers() -> HeaderMap {
        let token = format!("Bearer {TOKEN}").parse().unwrap();
        HeaderMap::from_iter([(AUTHORIZATION, token)])
    }

    fn project(id: &str, name: String) -> CreateProject {
        CreateProject {
            actor_id: 1,
            id: id.into(),
            key: name.clone(),
            name,
            description: None,
            is_default: true,
        }
    }

    fn status(reply: Result<impl Sized, ApiError>) -> (u16, &'static str) {
        reply.map_or_else(|error| (error.0.as_u16(), error.1), |_| (200, ""))
    }

    /// Two sidecars, because one of them runs these writes in turn.
    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_sidecar_keeps_one_default_project() {
        // Once with the schema of Bun alone, once with the one of the server.
        for managed in [false, true] {
            let database = TestDatabase::create().await;
            database.prepare(&[]).await.unwrap();
            let mut db = database.db().await;
            if !managed {
                db.batch_execute(
                    r#"
                    DROP TRIGGER veriqorn_one_default_project ON public.project;
                    DROP INDEX public."UQ_project_isDefault";
                "#,
                )
                .await
                .unwrap();
            }
            let (one, two) = (sidecar(&database).await, sidecar(&database).await);
            let open = db.transaction().await.unwrap();
            lock_projects(&open).await.unwrap();
            let (a, b, ()) = tokio::join!(
                create(
                    State(one.clone()),
                    headers(),
                    Json(project("a", "Shop".into()))
                ),
                create(
                    State(two.clone()),
                    headers(),
                    Json(project("b", "Shop".into()))
                ),
                async {
                    database.wait_for_blocked(2).await;
                    open.commit().await.unwrap();
                }
            );
            assert_eq!((status(a), status(b)), ((200, ""), (200, "")));
            let marked = r#"SELECT string_agg(id, ',') FROM public.project WHERE "isDefault""#;
            let holder: String = db.query_one(marked, &[]).await.unwrap().get(0);
            assert!(holder == "a" || holder == "b", "{holder}");

            let open = db.transaction().await.unwrap();
            lock_projects(&open).await.unwrap();
            let mark = |state: &AppState, id: &str| {
                let request = SetProjectDefault {
                    actor_id: 1,
                    is_default: true,
                };
                set_project_default(
                    State(state.clone()),
                    Path(id.into()),
                    headers(),
                    Json(request),
                )
            };
            let (a, b, ()) = tokio::join!(mark(&one, "a"), mark(&two, "default"), async {
                database.wait_for_blocked(2).await;
                open.commit().await.unwrap();
            });
            assert_eq!((status(a), status(b)), ((200, ""), (200, "")));
            let holder: String = db.query_one(marked, &[]).await.unwrap().get(0);
            assert!(holder == "a" || holder == "default", "{holder}");
            let missing = mark(&one, "missing").await;
            assert_eq!(status(missing), (404, "PROJECT_NOT_FOUND"));
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_sidecar_reports_a_key_without_room_for_a_suffix() {
        let database = TestDatabase::create().await;
        database.prepare(&[]).await.unwrap();
        let state = sidecar(&database).await;
        let longest = "n".repeat(KEY_LENGTH);
        let first = create(
            State(state.clone()),
            headers(),
            Json(project("a", longest.clone())),
        );
        assert_eq!(status(first.await), (200, ""));
        let second = create(
            State(state.clone()),
            headers(),
            Json(project("b", longest.clone())),
        );
        assert_eq!(status(second.await), (409, "PROJECT_KEY_BUSY"));
        // The default project cannot be renamed here, so another one follows.
        for (id, name) in [("c", "Other"), ("d", "Last")] {
            let saved = create(
                State(state.clone()),
                headers(),
                Json(project(id, name.into())),
            );
            assert_eq!(status(saved.await), (200, ""));
        }
        let rename = UpdateDetails {
            actor_id: 1,
            key: Some(longest),
            name: None,
            description: None,
            update_description: false,
        };
        let renamed = update_details(State(state), Path("c".into()), headers(), Json(rename));
        assert_eq!(status(renamed.await), (409, "PROJECT_KEY_BUSY"));
    }
}
