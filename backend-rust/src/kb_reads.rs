use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
pub(super) struct ArticleListQuery {
    category: Option<String>,
}

pub(super) async fn get_status_snapshot(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "KB_STATUS_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let row = state
        .db
        .query_one(
            r#"SELECT json_build_object(
                   'projectId', $1::text,
                   'articleCount', counts.article_count,
                   'lastGeneratedAt', latest."generatedAt",
                   'indexVersion', latest."indexVersion"
               )
               FROM (
                   SELECT COUNT(*)::bigint AS article_count
                   FROM public.kb_article AS article
                   WHERE article."projectId" = $1
               ) AS counts
               LEFT JOIN LATERAL (
                   SELECT article."generatedAt", article."indexVersion"
                   FROM public.kb_article AS article
                   WHERE article."projectId" = $1
                   ORDER BY article."generatedAt" DESC
                   LIMIT 1
               ) AS latest ON TRUE"#,
            &[&project_id],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "KB_STATUS_READ_FAILED",
                "Unable to read knowledge-base status".into(),
            )
        })?;
    let snapshot: Value = row.get(0);
    Ok(Json(json!({ "snapshot": snapshot })))
}

pub(super) async fn get_article(
    State(state): State<AppState>,
    Path((project_id, slug)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || slug.is_empty() || slug.len() > 255 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "KB_ARTICLE_VALIDATION",
            "Invalid project or article slug".into(),
        ));
    }
    let row = state
        .db
        .query_opt(
            r#"SELECT row_to_json(article) FROM public.kb_article AS article
               WHERE article."projectId" = $1 AND article.slug = $2 LIMIT 1"#,
            &[&project_id, &slug],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "KB_ARTICLE_READ_FAILED",
                "Unable to read knowledge-base article".into(),
            )
        })?;
    let article = row.map_or(Value::Null, |row| row.get::<_, Value>(0));
    Ok(Json(json!({ "article": article })))
}

pub(super) async fn list_categories(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "KB_CATEGORY_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let row = state
        .db
        .query_one(
            r#"SELECT COALESCE(json_agg(json_build_object('category', grouped.category, 'count', grouped.count)), '[]'::json) FROM (
                   SELECT article.category, COUNT(*)::integer AS count
                   FROM public.kb_article AS article
                   WHERE article."projectId" = $1
                   GROUP BY article.category
               ) AS grouped"#,
            &[&project_id],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "KB_CATEGORY_READ_FAILED",
                "Unable to read knowledge-base categories".into(),
            )
        })?;
    let categories: Value = row.get(0);
    Ok(Json(json!({ "categories": categories })))
}

pub(super) async fn list_articles(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Query(query): Query<ArticleListQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "KB_ARTICLE_LIST_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let category = query.category.filter(|category| !category.is_empty());
    let row = state
        .db
        .query_one(
            r#"SELECT COALESCE(
                   json_agg(row_to_json(article) ORDER BY article."order" ASC, article.category ASC),
                   '[]'::json
               )
               FROM public.kb_article AS article
               WHERE article."projectId" = $1
                 AND ($2::text IS NULL OR article.category = $2)"#,
            &[&project_id, &category],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "KB_ARTICLE_LIST_READ_FAILED",
                "Unable to read knowledge-base articles".into(),
            )
        })?;
    let articles: Value = row.get(0);
    Ok(Json(json!({ "articles": articles })))
}

pub(super) async fn get_generation_job(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "KB_JOB_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "RUST_BUSY",
            "Rust read capacity is full".into(),
        )
    })?;
    let key = format!("aiKbGenerationJob:{project_id}");
    let row = state
        .db
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "KB_JOB_READ_FAILED",
                "Unable to read KB generation job".into(),
            )
        })?;
    let value = row.map(|row| row.get::<_, String>(0));
    Ok(Json(json!({ "projectId": project_id, "value": value })))
}
