//! What the AI domains share: stored credentials, the source index and the
//! evidence search. The routes are in `domains/ai_*.rs`, and `server/llm.rs`
//! talks to the configured model.
//!
//! * [`secrets`] encrypts the credentials in the AI settings and hides them;
//! * [`repositories`] and [`git`] read the sources without what [`ignored`] names,
//!   [`catalog`] stores the index, [`jobs`] builds it and [`auto_index`] decides
//!   when;
//! * [`search`] finds evidence in the index;
//! * [`connectors`] asks Sentry, Kibana and Grafana.
//!
//! Every request leaves through [`super::outbound`].

pub mod auto_index;
pub mod catalog;
pub mod connectors;
pub mod git;
mod ignored;
pub mod jobs;
mod phrase;
pub mod repositories;
pub mod search;
pub mod secrets;
pub mod structure;
#[cfg(test)]
pub mod testing;

use super::{
    auth::{
        CurrentUser, confirm_admin,
        project::{self, ProjectRole},
    },
    error::HttpError,
    state::ServerState,
};
use std::{env, path::PathBuf};
use tokio_postgres::Transaction;

pub struct AiConfig {
    /// Local sources may be indexed only inside these directories.
    pub repository_roots: Vec<PathBuf>,
    /// `VERIQORN_AI_SEARCH_ENGINE=legacy` turns the search by lines off.
    pub search_lines: bool,
}

impl AiConfig {
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let base = env::current_dir().unwrap_or_default();
        let roots = lookup("LOCAL_REPOSITORY_ROOTS").unwrap_or_else(|| {
            "backend/src,frontend/src,packages/contracts/src,kb-site/src,test".into()
        });
        Self {
            repository_roots: roots
                .split(',')
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .map(|root| base.join(root))
                .collect(),
            search_lines: lookup("VERIQORN_AI_SEARCH_ENGINE")
                .is_none_or(|engine| engine.trim() != "legacy"),
        }
    }
}

/// The state of the AI features in this process.
#[derive(Default)]
pub struct Ai {
    pub(super) catalogs: catalog::Catalogs,
    /// Wakes the worker of the index jobs.
    pub(super) jobs: tokio::sync::Notify,
    pub(super) auto_index: auto_index::Runtime,
    pub(super) searches: search::Counters,
    /// Wakes the worker of the knowledge-base jobs.
    pub(super) knowledge: tokio::sync::Notify,
}

/// Starts the background work: index jobs and automatic indexing.
pub fn start(state: &ServerState) {
    tokio::spawn(jobs::worker(state.clone()));
    tokio::spawn(auto_index::run(state.clone()));
}

pub async fn read_setting(state: &ServerState, key: &str) -> Result<Option<String>, HttpError> {
    let db = state.db().await?;
    let sql = "SELECT value FROM public.settings WHERE key = $1";
    let row = db.query_opt(sql, &[&key]).await?;
    Ok(row.map(|row| row.get(0)))
}

pub async fn write_setting(
    transaction: &Transaction<'_>,
    key: &str,
    value: &str,
) -> Result<(), HttpError> {
    transaction
        .execute(
            r#"INSERT INTO public.settings (key, value) VALUES ($1, $2)
           ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, "updatedAt" = now()"#,
            &[&key, &value],
        )
        .await?;
    Ok(())
}

/// The names of a setting that belongs to `project`. Settings that Bun wrote
/// without a project belong to the system project, whichever project is marked
/// as default.
fn project_keys(key: &str, project: &str) -> Vec<String> {
    let mut keys = vec![format!("{key}:{project}")];
    if project == project::DEFAULT_PROJECT_ID {
        keys.push(key.to_owned());
    }
    keys
}

/// An active project. Nothing means the system project.
pub async fn active_project(state: &ServerState, id: Option<&str>) -> Result<String, HttpError> {
    let id = id.map(str::trim).filter(|id| !id.is_empty());
    let id = id.unwrap_or(project::DEFAULT_PROJECT_ID);
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    project::lock_active(&transaction, id).await?;
    Ok(id.to_owned())
}

/// Repeats the check of `AdminUser` after the body was read, for work that is
/// not a transaction: a call to another server or an index job.
pub async fn still_admin(state: &ServerState, user: &CurrentUser) -> Result<(), HttpError> {
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, user).await
}

/// Whether the user may see the sources that were indexed for a project.
pub async fn may_view(
    state: &ServerState,
    user: &CurrentUser,
    project: &str,
) -> Result<bool, HttpError> {
    let grant = project::grant(state, user, project).await?;
    Ok(!grant.archived && grant.allows(ProjectRole::Viewer))
}

/// At most `limit` UTF-16 units, the length of a JavaScript string. A character
/// is never cut in half.
pub fn prefix(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (index, character) in text.char_indices() {
        units += character.len_utf16();
        if units > limit {
            return &text[..index];
        }
    }
    text
}

/// `Number.prototype.toFixed` as a number: a tie goes up.
pub fn to_fixed(value: f64, digits: i32) -> f64 {
    let scale = 10_f64.powi(digits);
    let scaled = value * scale;
    if scaled.fract() == 0.5 && scaled / scale == value {
        return scaled.ceil() / scale;
    }
    format!("{value:.*}", digits.unsigned_abs() as usize)
        .parse()
        .unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved settings hold relative paths such as `backend/src`, which Bun
    /// resolved against `/app`.
    #[test]
    fn the_image_of_the_server_resolves_relative_paths_under_app() {
        let dockerfile = include_str!("../../../Dockerfile").replace('\r', "");
        let server = dockerfile
            .split("\nFROM ")
            .find(|stage| {
                let first = stage.lines().next().unwrap_or_default();
                first.ends_with(" AS server")
            })
            .expect("a server stage");
        assert!(server.lines().any(|line| line == "WORKDIR /app"));
    }

    #[test]
    fn numbers_and_text_are_cut_like_in_javascript() {
        assert_eq!(to_fixed(0.125, 2), 0.13);
        assert_eq!(to_fixed(1.005, 2), 1.0);
        assert_eq!(to_fixed(44.444, 1), 44.4);
        assert_eq!(prefix("ab🚀c", 3), "ab");
        assert_eq!(prefix("ab🚀c", 4), "ab🚀");
        assert_eq!(prefix("ab", 4), "ab");
    }

    #[test]
    fn the_search_by_lines_is_the_default() {
        let config = AiConfig::from_lookup(|_| None);
        assert!(config.search_lines && config.repository_roots.len() == 5);
        assert!(!AiConfig::from_lookup(|_| Some("legacy".into())).search_lines);
    }
}
