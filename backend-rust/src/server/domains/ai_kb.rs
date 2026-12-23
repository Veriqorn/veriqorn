//! The knowledge base of a project: articles that are generated from its source
//! index, and the job that generates them.
//!
//! [`jobs`] keeps the job in the database and runs it, [`articles`] writes the
//! text.

mod articles;
mod chat;
mod jobs;
#[cfg(test)]
mod tests;

pub use jobs::worker;

use crate::server::{
    auth::{
        ProjectMaintainer, ProjectViewer,
        project::{self, ProjectRole},
    },
    error::HttpError,
    http::{Reply, ok},
    routes::Routes,
    state::ServerState,
    timestamps,
};
use axum::extract::{Path, Query, State};
use serde_json::{Value, json};

/// An article as the API gives it: without the excerpts of source code that Bun
/// stored with it.
const ARTICLE: &str = r#"to_jsonb(article) || jsonb_build_object('metadata',
    CASE jsonb_typeof(article.metadata)
        WHEN 'object' THEN article.metadata - 'evidenceBrief'
        ELSE article.metadata
    END)"#;
const TIMESTAMPS: &[&str] = &[
    "generatedAt",
    "createdAt",
    "updatedAt",
    "startedAt",
    "finishedAt",
    "lastGeneratedAt",
];

pub fn routes() -> Routes {
    Routes::default()
        .get("/api/v1/projects/{projectId}/kb/articles", list)
        .get("/api/v1/projects/{projectId}/kb/articles/{slug}", show)
        .get("/api/v1/projects/{projectId}/kb/categories", categories)
        .get("/api/v1/projects/{projectId}/kb/status", status)
        .post("/api/v1/projects/{projectId}/kb/generation-jobs", generate)
        .post("/api/v1/projects/{projectId}/kb/chat-streams", chat::ask)
}

async fn list(
    State(state): State<ServerState>,
    access: ProjectViewer,
    Query(query): Query<Vec<(String, String)>>,
) -> Result<Reply, HttpError> {
    let category = query
        .into_iter()
        .find_map(|(name, value)| (name == "category" && !value.is_empty()).then_some(value));
    if category.as_ref().is_some_and(|name| name.contains('\0')) {
        return Ok(ok(json!([])));
    }
    let sql = format!(
        r#"SELECT COALESCE(json_agg({ARTICLE} ORDER BY article."order", article.category, article.id), '[]')
           FROM public.kb_article AS article
           WHERE article."projectId" = $1 AND ($2::text IS NULL OR article.category = $2)"#
    );
    let db = state.db().await?;
    let row = db.query_one(&sql, &[&access.project_id, &category]).await?;
    Ok(ok(timestamps::publish(row.get(0), TIMESTAMPS)))
}

async fn show(
    State(state): State<ServerState>,
    access: ProjectViewer,
    Path((_, slug)): Path<(String, String)>,
) -> Result<Reply, HttpError> {
    let missing = || HttpError::not_found("ARTICLE_NOT_FOUND", "KB article not found");
    if slug.contains('\0') {
        return Err(missing());
    }
    let sql = format!(
        r#"SELECT {ARTICLE} FROM public.kb_article AS article
           WHERE article."projectId" = $1 AND article.slug = $2"#
    );
    let db = state.db().await?;
    let row = db
        .query_opt(&sql, &[&access.project_id, &slug])
        .await?
        .ok_or_else(missing)?;
    Ok(ok(timestamps::publish(row.get(0), TIMESTAMPS)))
}

async fn categories(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let sql = r#"SELECT COALESCE(json_agg(json_build_object('category', category, 'count', count)
               ORDER BY category), '[]')
           FROM (SELECT category, count(*) AS count FROM public.kb_article
                 WHERE "projectId" = $1 GROUP BY category) AS grouped"#;
    let db = state.db().await?;
    let row = db.query_one(sql, &[&access.project_id]).await?;
    Ok(ok(row.get::<_, Value>(0)))
}

async fn status(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let project = &access.project_id;
    let db = state.db().await?;
    let sql = r#"SELECT json_build_object(
               'articleCount', count(*),
               'lastGeneratedAt', max("generatedAt"),
               'indexVersion', (array_agg("indexVersion" ORDER BY "generatedAt" DESC))[1])
           FROM public.kb_article WHERE "projectId" = $1"#;
    let mut status: Value = db.query_one(sql, &[project]).await?.get(0);
    let job = match jobs::show(&db, project).await? {
        Some(job) => job,
        None => jobs::left_by_bun(&db, project).await?.unwrap_or_default(),
    };
    for field in [
        "jobId",
        "status",
        "startedAt",
        "finishedAt",
        "updatedAt",
        "message",
        "progress",
    ] {
        status[field] = job[field].clone();
    }
    status["isGenerating"] = matches!(job["status"].as_str(), Some("queued" | "running")).into();
    Ok(ok(timestamps::publish(status, TIMESTAMPS)))
}

async fn generate(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
) -> Result<Reply, HttpError> {
    let project = &access.project_id;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project, role).await?;
    let (id, added) = jobs::enqueue(&transaction, project).await?;
    transaction.commit().await?;
    state.ai.knowledge.notify_one();
    Ok(ok(json!({
        "jobId": id,
        "status": "running",
        "message": if added {
            "KB generation started."
        } else {
            "KB generation is already running for this project."
        },
    })))
}
