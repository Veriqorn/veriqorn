//! The index of a project: the text of its indexed source files.
//!
//! It is stored where the Bun backend kept it, in two settings that change
//! together. `aiAnalysisIndexCatalogFull:<project>` holds the files, cut into
//! chunks that overlap, and `aiAnalysisIndexCatalog:<project>` a summary. In
//! memory the chunks are whole files again.

use super::{
    ignored, jobs, project_keys,
    repositories::{self, Repository},
    write_setting,
};
use crate::{
    index_tokens::tokenize,
    server::{auth::project, error::HttpError, state::ServerState, timestamps::now},
};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Range,
    sync::Arc,
};
use tokio::sync::Mutex;
use tokio_postgres::GenericClient;

const FULL: &str = "aiAnalysisIndexCatalogFull";
const SUMMARY: &str = "aiAnalysisIndexCatalog";

/// The source text that one project may index.
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
/// A stored index has the text twice: as it is and as words.
const MAX_STORED_BYTES: i32 = 256 * 1024 * 1024;
const MAX_CACHED: usize = 4;
/// The repository of a chunk that names none.
const UNNAMED: &str = "default";

/// Chunks are counted in UTF-16 units, like the strings of JavaScript.
const CHUNK_UNITS: usize = 1600;
/// The distance between the starts of two chunks.
pub const CHUNK_STEP: usize = 1440;

#[derive(Clone, Debug, PartialEq)]
pub struct SourceFile {
    pub repository: String,
    pub path: String,
    pub content: String,
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub generated_at: String,
    pub repository_ids: Vec<String>,
    pub files: Vec<SourceFile>,
}

/// What the index was built from, to skip a repository without changes.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Revision {
    /// For a local repository its fingerprint.
    pub commit: String,
    /// A digest of the configuration that selects the files.
    pub config: String,
    /// See [`Repository::address`].
    #[serde(default)]
    pub address: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub generated_at: String,
    #[serde(default)]
    pub revisions: BTreeMap<String, Revision>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredCatalog {
    generated_at: String,
    repository_ids: Vec<String>,
    chunks: Vec<StoredChunk>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredChunk {
    file_path: String,
    content: String,
    #[serde(default)]
    chunk_index: usize,
    #[serde(default)]
    repository_id: Option<String>,
}

/// Where a chunk is in its file, in bytes. The end of a chunk never cuts a
/// character.
pub fn chunks(content: &str) -> Vec<Range<usize>> {
    let mut chunks = Vec::new();
    let mut units = 0;
    // The starts of the chunks that are still open: there are at most two.
    let mut open = vec![0];
    for (index, character) in content.char_indices() {
        let next = units + character.len_utf16();
        let start = (chunks.len() + open.len()) * CHUNK_STEP;
        if units <= start && start < next {
            open.push(index);
        }
        if next > chunks.len() * CHUNK_STEP + CHUNK_UNITS {
            chunks.push(open.remove(0)..index);
        }
        units = next;
    }
    // A chunk that would only repeat the end of the one before it is left out.
    chunks.push(open.remove(0)..content.len());
    chunks
}

/// Adds the next chunk to the text of a file, without the part it repeats.
fn join(text: &mut String, units: &mut usize, index: usize, chunk: &str) {
    let mut repeated = units.saturating_sub(index * CHUNK_STEP);
    let mut start = text.len();
    for (position, character) in text.char_indices().rev() {
        if repeated == 0 {
            break;
        }
        repeated = repeated.saturating_sub(character.len_utf16());
        start = position;
    }
    let rest = chunk.strip_prefix(&text[start..]).unwrap_or(chunk);
    text.push_str(rest);
    // A chunk may be missing. The next one still counts from its own place.
    let end = index * CHUNK_STEP + chunk.encode_utf16().count();
    *units = end.max(*units);
}

impl Catalog {
    pub fn paths(&self) -> Vec<&str> {
        let paths: BTreeSet<&str> = self.files.iter().map(|file| file.path.as_str()).collect();
        paths.into_iter().collect()
    }

    pub fn chunk_count(&self) -> usize {
        self.files
            .iter()
            .map(|file| chunks(&file.content).len())
            .sum()
    }

    fn parse(raw: &str) -> Option<Self> {
        let stored: StoredCatalog = serde_json::from_str(raw).ok()?;
        let mut files: Vec<SourceFile> = Vec::new();
        let mut lengths = Vec::new();
        let mut positions = HashMap::new();
        for chunk in stored.chunks {
            let repository = chunk.repository_id.unwrap_or_else(|| UNNAMED.into());
            let key = (repository, chunk.file_path);
            let position = *positions
                .entry(key)
                .or_insert_with_key(|(repository, path)| {
                    files.push(SourceFile {
                        repository: repository.clone(),
                        path: path.clone(),
                        content: String::new(),
                    });
                    lengths.push(0);
                    files.len() - 1
                });
            join(
                &mut files[position].content,
                &mut lengths[position],
                chunk.chunk_index,
                &chunk.content,
            );
        }
        Some(Self {
            generated_at: stored.generated_at,
            repository_ids: stored.repository_ids,
            files,
        })
    }

    /// Only the files that these repositories select.
    fn selected(mut self, repositories: &[Repository]) -> Self {
        let find = |id: &str| repositories.iter().find(|repository| repository.id == id);
        // Without a name a file can only be from the one repository of the index.
        if let [only] = self.repository_ids.as_slice() {
            for file in &mut self.files {
                if file.repository == UNNAMED {
                    file.repository.clone_from(only);
                }
            }
        }
        self.repository_ids.retain(|id| find(id).is_some());
        self.files.retain(|file| {
            find(&file.repository).is_some_and(|repository| repository.takes(&file.path))
                && !ignored::holds_secret(&file.content)
        });
        self
    }

    /// The value of the full setting. Every field is written, as Bun required.
    fn to_json(&self) -> Result<String, HttpError> {
        let mut raw = format!(
            r#"{{"generatedAt":{},"repositoryIds":{},"chunks":["#,
            json!(self.generated_at),
            json!(self.repository_ids)
        );
        let mut first = true;
        for file in &self.files {
            for (index, range) in chunks(&file.content).into_iter().enumerate() {
                let content = &file.content[range];
                if !std::mem::take(&mut first) {
                    raw.push(',');
                }
                raw.push_str(
                    &json!({
                        "filePath": file.path,
                        "content": content,
                        "chunkIndex": index,
                        "repositoryId": file.repository,
                        "tokens": tokenize(content),
                    })
                    .to_string(),
                );
                if raw.len() > MAX_STORED_BYTES as usize - 16 {
                    return Err(too_large());
                }
            }
        }
        raw.push_str("]}");
        Ok(raw)
    }
}

fn too_large() -> HttpError {
    HttpError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "INDEX_CATALOG_TOO_LARGE",
        "The index of this project is too large. Limit it with includeExtensions and excludeDirs",
    )
}

/// The indexes that were used last.
#[derive(Default)]
pub struct Catalogs(Mutex<Vec<Cached>>);

impl Catalogs {
    pub async fn chunks_in_memory(&self) -> usize {
        let cache = self.0.lock().await;
        cache.iter().map(|entry| entry.catalog.chunk_count()).sum()
    }
}

struct Cached {
    project: String,
    /// The key and the version of the row.
    version: (String, String),
    /// The settings that have selected the files.
    settings: String,
    catalog: Arc<Catalog>,
}

/// The index of a project, or `None` when it has none or it cannot be read. A
/// new index job builds it again.
///
/// The settings can have changed since it was built. So this leaves out the files
/// of a repository that they do not name any more, and those that they exclude.
pub async fn load(state: &ServerState, project: &str) -> Result<Option<Arc<Catalog>>, HttpError> {
    let index = with_repositories(state, project).await?;
    Ok(index.map(|(catalog, _)| catalog))
}

/// Like [`load`], but also without the files of local repositories that are gone or
/// ignored now. It looks at every file on the disk.
pub async fn present(
    state: &ServerState,
    project: &str,
) -> Result<Option<Arc<Catalog>>, HttpError> {
    let Some((catalog, repositories)) = with_repositories(state, project).await? else {
        return Ok(None);
    };
    let roots = state.config.ai.repository_roots.clone();
    let present = tokio::task::spawn_blocking(move || {
        let mut locals = repositories::locals(&repositories, &roots);
        let mut is_there = |file: &SourceFile| match locals.get_mut(&file.repository) {
            Some(Some(local)) => local.has(&file.path),
            Some(None) => false,
            None => true,
        };
        let there: Vec<bool> = catalog.files.iter().map(&mut is_there).collect();
        if !there.contains(&false) {
            return catalog;
        }
        let files = catalog.files.iter().zip(there);
        Arc::new(Catalog {
            generated_at: catalog.generated_at.clone(),
            repository_ids: catalog.repository_ids.clone(),
            files: files
                .filter(|(_, there)| *there)
                .map(|(file, _)| file.clone())
                .collect(),
        })
    });
    present.await.map(Some).map_err(HttpError::internal)
}

/// The index of [`load`] and the repositories that its files are from.
pub async fn with_repositories(
    state: &ServerState,
    project: &str,
) -> Result<Option<(Arc<Catalog>, Arc<Vec<Repository>>)>, HttpError> {
    let mut repositories = repositories::known(state, project).await?;
    if repositories.is_empty() {
        return Ok(None);
    }
    let summary = summary(&**state.db().await?, project).await?;
    let revisions = summary.unwrap_or_default().revisions;
    // Another repository can have taken the name since.
    repositories.retain(|repository| {
        let indexed = revisions
            .get(&repository.id)
            .map(|revision| &revision.address);
        indexed.is_none_or(|address| address.is_empty() || *address == repository.address())
    });
    let settings = repositories
        .iter()
        .map(|repository| format!("{:?} {}\n", repository.id, repository.config()))
        .collect();
    let repositories = Arc::new(repositories);
    let catalog = read(state, project, repositories.clone(), settings).await?;
    Ok(catalog
        .filter(|catalog| !catalog.repository_ids.is_empty())
        .map(|catalog| (catalog, repositories)))
}

/// The whole index as it was built, for the next index job.
pub async fn stored(state: &ServerState, project: &str) -> Result<Option<Catalog>, HttpError> {
    // One index is read at a time, because it takes a lot of memory.
    let _cache = state.ai.catalogs.0.lock().await;
    let db = state.db().await?;
    let Some((key, _)) = newest(&**db, project).await? else {
        return Ok(None);
    };
    Ok(fetch(&**db, &key).await?.map(|(catalog, _)| catalog))
}

/// The key and the version of the row that holds the index.
async fn newest(
    db: &impl GenericClient,
    project: &str,
) -> Result<Option<(String, String)>, HttpError> {
    let keys = project_keys(FULL, project);
    let row = db
        .query_opt(
            "SELECT key::text, xmin::text, octet_length(value) FROM public.settings
             WHERE key = ANY($1) ORDER BY array_position($1, key::text) LIMIT 1",
            &[&keys],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<_, i32>(2) > MAX_STORED_BYTES {
        return Err(too_large());
    }
    Ok(Some((row.get(0), row.get(1))))
}

/// The index in a row and the version of that. The row may have changed since
/// [`newest`].
async fn fetch(db: &impl GenericClient, key: &str) -> Result<Option<(Catalog, String)>, HttpError> {
    let sql = "SELECT value, xmin::text FROM public.settings WHERE key = $1";
    let Some(row) = db.query_opt(sql, &[&key]).await? else {
        return Ok(None);
    };
    let raw: String = row.get(0);
    let parsed = tokio::task::spawn_blocking(move || Catalog::parse(&raw));
    let parsed = parsed.await.map_err(HttpError::internal)?;
    Ok(parsed.map(|catalog| (catalog, row.get(1))))
}

async fn read(
    state: &ServerState,
    project: &str,
    repositories: Arc<Vec<Repository>>,
    settings: String,
) -> Result<Option<Arc<Catalog>>, HttpError> {
    let mut cache = state.ai.catalogs.0.lock().await;
    let db = state.db().await?;
    let Some(version) = newest(&**db, project).await? else {
        return Ok(None);
    };
    let position = cache.iter().position(|entry| entry.project == project);
    if let Some(entry) = position.map(|position| cache.remove(position))
        && entry.version == version
        && entry.settings == settings
    {
        let catalog = entry.catalog.clone();
        cache.push(entry);
        return Ok(Some(catalog));
    }
    let Some((catalog, row)) = fetch(&**db, &version.0).await? else {
        return Ok(None);
    };
    drop(db);
    let selected = tokio::task::spawn_blocking(move || catalog.selected(&repositories));
    let catalog = Arc::new(selected.await.map_err(HttpError::internal)?);
    if cache.len() >= MAX_CACHED {
        cache.remove(0);
    }
    cache.push(Cached {
        project: project.to_owned(),
        version: (version.0, row),
        settings,
        catalog: catalog.clone(),
    });
    Ok(Some(catalog))
}

/// The small setting next to the index. An unreadable one counts as none.
pub async fn summary(db: &impl GenericClient, project: &str) -> Result<Option<Summary>, HttpError> {
    let keys = project_keys(SUMMARY, project);
    let sql = "SELECT value FROM public.settings
               WHERE key = ANY($1) ORDER BY array_position($1, key::text) LIMIT 1";
    let row = db.query_opt(sql, &[&keys]).await?;
    Ok(row.and_then(|row| serde_json::from_str(row.get(0)).ok()))
}

/// Replaces the index of an active project. Returns the number of chunks.
///
/// With a `job`, the job is completed in the same transaction, and nothing is
/// written when the job is no longer the one of this worker.
pub async fn publish(
    state: &ServerState,
    project: &str,
    mut catalog: Catalog,
    revisions: BTreeMap<String, Revision>,
    job: Option<(&jobs::Claim, Option<&str>)>,
) -> Result<usize, HttpError> {
    catalog.generated_at = now();
    let built = tokio::task::spawn_blocking(move || {
        let count = catalog.chunk_count();
        let summary = json!({
            "generatedAt": catalog.generated_at,
            "repositoryIds": catalog.repository_ids,
            "chunkCount": count,
            "revisions": revisions,
        });
        Ok::<_, HttpError>((catalog.to_json()?, summary.to_string(), count))
    });
    let (full, summary, count) = built.await.map_err(HttpError::internal)??;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    project::lock_active(&transaction, project).await?;
    if let Some((claim, message)) = job {
        // This also locks the job, so it cannot be taken over until the commit.
        jobs::complete(&transaction, claim, count, message).await?;
    }
    // Both settings change under one lock of the project.
    let lock = format!("veriqorn/ai-index-catalog-pair:{project}");
    transaction
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&lock],
        )
        .await?;
    write_setting(&transaction, &format!("{SUMMARY}:{project}"), &summary).await?;
    write_setting(&transaction, &format!("{FULL}:{project}"), &full).await?;
    transaction.commit().await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, content: &str) -> SourceFile {
        SourceFile {
            repository: "app".into(),
            path: path.into(),
            content: content.into(),
        }
    }

    #[test]
    fn chunks_overlap_and_never_cut_a_character() {
        let lengths = |content: &str| {
            chunks(content)
                .into_iter()
                .map(|range| content[range].encode_utf16().count())
                .collect::<Vec<_>>()
        };
        assert_eq!(chunks(""), vec![Range { start: 0, end: 0 }]);
        assert_eq!(lengths(&"a".repeat(1600)), [1600]);
        assert_eq!(lengths(&"a".repeat(1601)), [1600, 161]);
        assert_eq!(lengths(&"a".repeat(3041)), [1600, 1600, 161]);
        // Both ends of the first chunks fall into a pair of surrogates.
        let shifted = format!("a{}", "🚀".repeat(2000));
        assert_eq!(lengths(&shifted), [1599, 1600, 1122]);
    }

    #[test]
    fn a_stored_index_is_read_back() {
        let long: String = (0..900).map(|n| format!("line {n} 🚀 текст\n")).collect();
        let catalog = Catalog {
            generated_at: "2026-01-02T03:04:05.678Z".into(),
            repository_ids: vec!["app".into()],
            files: vec![file("src/a.rs", &long), file("src/b.rs", "fn main() {}\n")],
        };
        let raw = catalog.to_json().unwrap();
        assert!(crate::index_catalog::validate_catalog("full", &raw));
        let read = Catalog::parse(&raw).unwrap();
        assert_eq!(read.files, catalog.files);
        assert_eq!(read.repository_ids, catalog.repository_ids);
        assert_eq!(read.paths(), ["src/a.rs", "src/b.rs"]);
        assert!(Catalog::parse("[]").is_none());
    }

    #[test]
    fn an_index_of_bun_with_a_missing_chunk_keeps_the_rest() {
        let chunk = |index: usize, content: String| json!({"filePath": "a", "content": content, "chunkIndex": index, "tokens": ["x"]});
        let raw = json!({
            "generatedAt": "x", "repositoryIds": [],
            "chunks": [
                chunk(0, "a".repeat(1600)),
                chunk(2, "b".repeat(1600)),
                chunk(3, format!("{}c", "b".repeat(160))),
            ],
        });
        let read = Catalog::parse(&raw.to_string()).unwrap();
        let expected = format!("{}{}c", "a".repeat(1600), "b".repeat(1600));
        assert_eq!(read.files[0].content, expected);
        assert_eq!(read.files[0].repository, "default");
    }
}
