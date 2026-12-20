use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CreateProject {
    actor_id: i32,
    id: String,
    key: String,
    name: String,
    description: Option<String>,
    #[serde(default)]
    is_default: bool,
}

pub(super) async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateProject>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    let writer = state.writer.as_deref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let base_key = slugify_project_key(&request.key);
    for _ in 0..8 {
        let existing = writer
            .query(
                r#"
            SELECT key FROM public.project
            WHERE (key = $1 OR key LIKE $1 || '-%')
              AND EXISTS (SELECT 1 FROM public."user" WHERE id = $2 AND role = 'admin')
        "#,
                &[&base_key, &request.actor_id],
            )
            .await
            .map_err(write_failed)?;
        let keys: HashSet<&str> = existing.iter().map(|row| row.get(0)).collect();
        let mut key = base_key.clone();
        let mut suffix = 1;
        while keys.contains(key.as_str()) {
            key = format!("{base_key}-{suffix}");
            suffix += 1;
        }
        let row = if request.is_default {
            writer.query_one(r#"
            WITH switch_lock AS MATERIALIZED (
                SELECT pg_advisory_xact_lock(6924751820119534001::bigint)
            ), admin AS MATERIALIZED (
                SELECT account.id FROM public."user" AS account CROSS JOIN switch_lock
                WHERE account.id = $1 AND account.role = 'admin'
            ), inserted AS (
                INSERT INTO public.project (id, key, name, description, "isDefault", "isArchived")
                SELECT $2, $3, $4, $5, TRUE, FALSE FROM admin
                ON CONFLICT (key) DO NOTHING RETURNING id
            ), cleared AS (
                UPDATE public.project AS other
                SET "isDefault" = FALSE, "updatedAt" = now()
                WHERE other."isDefault" AND other.id <> $2
                  AND EXISTS (SELECT 1 FROM inserted)
                RETURNING other.id
            )
            SELECT EXISTS (SELECT 1 FROM admin), (SELECT id FROM inserted), EXISTS (SELECT 1 FROM cleared)
        "#, &[&request.actor_id, &request.id, &key, &request.name, &request.description]).await
        } else {
            writer.query_one(r#"
            WITH admin AS MATERIALIZED (SELECT id FROM public."user" WHERE id = $1 AND role = 'admin'),
            inserted AS (
                INSERT INTO public.project (id, key, name, description, "isDefault", "isArchived")
                SELECT $2, $3, $4, $5, false, false FROM admin
                ON CONFLICT (key) DO NOTHING RETURNING id
            )
            SELECT EXISTS (SELECT 1 FROM admin), (SELECT id FROM inserted)
        "#, &[&request.actor_id, &request.id, &key, &request.name, &request.description]).await
        }.map_err(write_failed)?;
        if !row.get::<_, bool>(0) {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "ADMIN_REQUIRED",
                "Administrator access required".into(),
            ));
        }
        if let Some(id) = row.get::<_, Option<String>>(1) {
            return Ok(Json(json!({"id": id})));
        }
        // Only a confirmed unique-key conflict can retry the insert.
    }
    Err(ApiError(
        StatusCode::CONFLICT,
        "PROJECT_KEY_BUSY",
        "Unable to allocate a project key".into(),
    ))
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
        WITH switch_lock AS MATERIALIZED (
            SELECT pg_advisory_xact_lock(6924751820119534001::bigint)
        ), allowed AS MATERIALIZED (
            SELECT target.id FROM public.project AS target
            CROSS JOIN public."user" AS account
            CROSS JOIN switch_lock
            WHERE target.id = $1 AND NOT target."isArchived"
              AND account.id = $2 AND (account.role = 'admin' OR EXISTS (
                  SELECT 1 FROM public.project_membership AS member
                  WHERE member."projectId" = target.id AND member."userId" = account.id
                    AND member."projectRole" IN ('owner', 'maintainer')
              ))
            FOR UPDATE OF target
        ), changed AS (
            UPDATE public.project AS target
            SET "isDefault" = $3,
                "isArchived" = CASE WHEN $3 THEN FALSE ELSE target."isArchived" END,
                "updatedAt" = now()
            FROM allowed
            WHERE target.id = allowed.id AND (
                target."isDefault" IS DISTINCT FROM $3 OR ($3 AND target."isArchived")
            )
            RETURNING target.id
        ), cleared AS (
            UPDATE public.project AS other
            SET "isDefault" = FALSE, "updatedAt" = now()
            WHERE $3 AND other.id <> $1 AND other."isDefault"
              AND EXISTS (SELECT 1 FROM allowed)
            RETURNING other.id
        )
        SELECT EXISTS (SELECT 1 FROM public.project WHERE id = $1),
            EXISTS (SELECT 1 FROM allowed),
            EXISTS (SELECT 1 FROM changed),
            EXISTS (SELECT 1 FROM cleared)
    "#,
            &[&project, &request.actor_id, &request.is_default],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "PROJECT_DEFAULT_WRITE_FAILED",
                "Unable to change the default project".into(),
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
    Ok(StatusCode::NO_CONTENT)
}

fn slugify_project_key(value: &str) -> String {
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

        let occupied = writer
            .query(
                r#"
            SELECT key FROM public.project
            WHERE id <> $2 AND (key = $1 OR key LIKE $1 || '-%')
        "#,
                &[&base_key, &project],
            )
            .await
            .map_err(|_| details_write_failed())?;
        let occupied_keys: HashSet<String> = occupied.iter().map(|row| row.get(0)).collect();
        let mut candidate = base_key.clone();
        let mut suffix = 1usize;
        while occupied_keys.contains(&candidate) {
            candidate = format!("{base_key}-{suffix}");
            suffix += 1;
        }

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
    Err(ApiError(
        StatusCode::CONFLICT,
        "PROJECT_KEY_BUSY",
        "Unable to allocate a project key".into(),
    ))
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
            &[&project, &request.actor_id],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "PROJECT_ARCHIVE_WRITE_FAILED",
                "Unable to archive project".into(),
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
            "Default project cannot be archived".into(),
        ));
    }
    if row.get::<_, bool>(3) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "PROJECT_ARCHIVED",
            "Project is archived".into(),
        ));
    }
    let project = row.get::<_, Option<Value>>(4).ok_or_else(|| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PROJECT_ARCHIVE_WRITE_FAILED",
            "Unable to archive project".into(),
        )
    })?;
    Ok(Json(project))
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
