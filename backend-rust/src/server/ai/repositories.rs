//! The source repositories of a project and the files in them.

use super::{
    catalog::{MAX_SOURCE_BYTES, Revision, SourceFile},
    git::Remote,
    project_keys,
    secrets::{REPOSITORIES, Sealer},
};
use crate::server::{auth::project::DEFAULT_PROJECT_ID, error::HttpError, hex, state::ServerState};
use axum::http::HeaderValue;
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};
use url::Url;

const EXTENSIONS: &[&str] = &[
    ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".rs", ".java", ".kt", ".md", ".yaml", ".yml",
    ".json", ".sql",
];
const EXCLUDED: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    ".git",
    ".next",
    ".turbo",
    "coverage",
    "__pycache__",
    ".venv",
    "venv",
    ".cache",
    ".idea",
    ".vscode",
];
const MAX_FILES: usize = 50_000;
/// Changes when the same files give another index.
const INDEX_VERSION: &str = "1";

/// Which files of a repository are indexed.
#[derive(Clone, Default)]
pub struct Filter {
    /// Instead of the usual ones when not empty. With a dot, in lower case.
    extensions: Vec<String>,
    /// In addition to the usual ones.
    excluded: Vec<String>,
}

/// Counts what was taken from a repository.
#[derive(Default)]
pub struct Selection {
    files: usize,
    bytes: usize,
}

impl Filter {
    pub const MAX_FILE_BYTES: usize = 1_000_000;

    /// Whether to look into the directory.
    pub fn enters(&self, name: &str) -> bool {
        !EXCLUDED.contains(&name) && !self.excluded.iter().any(|excluded| excluded == name)
    }

    pub fn takes(&self, name: &str) -> bool {
        let extension = match name.rfind('.') {
            Some(position) if position > 0 => name[position..].to_lowercase(),
            _ => return false,
        };
        self.enters(name)
            && if self.extensions.is_empty() {
                EXTENSIONS.contains(&extension.as_str())
            } else {
                self.extensions.contains(&extension)
            }
    }
}

impl Selection {
    /// The text of a file, or `None` when the file is empty, large or binary.
    pub fn add(&mut self, data: &[u8]) -> Result<Option<String>, String> {
        if data.is_empty() || data.len() >= Filter::MAX_FILE_BYTES || data.contains(&0) {
            return Ok(None);
        }
        self.files += 1;
        self.bytes += data.len();
        if self.files > MAX_FILES || self.bytes > MAX_SOURCE_BYTES {
            return Err(format!(
                "it has more than {MAX_FILES} files or {} MiB of source text. Limit it with includeExtensions and excludeDirs",
                MAX_SOURCE_BYTES / 1024 / 1024
            ));
        }
        Ok(Some(String::from_utf8_lossy(data).into_owned()))
    }
}

pub struct Repository {
    pub id: String,
    source: Source,
    filter: Filter,
}

enum Source {
    Local(String),
    Remote {
        url: String,
        branch: Option<String>,
        /// The user name and the password.
        credentials: Option<(String, String)>,
    },
}

pub enum Content {
    /// The index has this revision already.
    Unchanged,
    Files(Vec<SourceFile>, Option<Revision>),
}

/// The sources of the platform itself, which Bun named by default.
const BUILT_IN: &[(&str, &str)] = &[
    ("backend-src", "backend/src"),
    ("frontend-src", "frontend/src"),
    ("contracts-src", "packages/contracts/src"),
    ("kb-site-src", "kb-site/src"),
    ("test-suite", "test"),
];

/// Whether one of the [`BUILT_IN`] repositories has this id.
pub fn is_built_in_id(id: &str) -> bool {
    BUILT_IN.iter().any(|(built_in, _)| *built_in == id)
}

/// The repositories that the settings name for a project. A list of nothing but
/// the sources of the platform itself is none, except for the system project.
///
/// Bun reads only the setting of the project once it exists, and creates it by
/// itself from the one that the settings page writes. So a later change on the
/// page has no effect there. Here the setting that was changed last counts.
pub async fn configured(state: &ServerState, project: &str) -> Result<Vec<Repository>, HttpError> {
    let keys = project_keys(REPOSITORIES, project);
    let rows = state
        .db()
        .await?
        .query(
            r#"SELECT value FROM public.settings WHERE key = ANY($1)
               ORDER BY "updatedAt" DESC, array_position($1, key::text)"#,
            &[&keys],
        )
        .await?;
    let sealer = Sealer::new(state);
    let mut built_in = Vec::new();
    for row in rows {
        let entries = sealer.reveal(REPOSITORIES, row.get(0))?;
        let mut seen = HashSet::new();
        let repositories: Vec<_> = entries
            .iter()
            .filter_map(Repository::parse)
            .filter(|repository| seen.insert(repository.id.clone()))
            .collect();
        // Bun stores a list of its own when it finds nothing better.
        if !repositories.is_empty() && !repositories.iter().all(Repository::is_built_in) {
            return Ok(repositories);
        }
        if built_in.is_empty() {
            built_in = repositories;
        }
    }
    // Bun gave a project without repositories the sources of the platform
    // itself. Only the system project may mean those.
    let may_be = project == DEFAULT_PROJECT_ID;
    Ok(if may_be { built_in } else { Vec::new() })
}

fn is_address(text: &str) -> bool {
    let scp = || {
        let (user, rest) = text.split_once('@')?;
        let (host, path) = rest.split_once(':')?;
        Some(![user, host, path].contains(&""))
    };
    text.contains("://") || scp().unwrap_or(false)
}

impl Repository {
    /// Reads an entry of the setting with its credentials in plain text.
    pub fn parse(entry: &Map<String, Value>) -> Option<Self> {
        let text = |name: &str| {
            let value = entry.get(name).and_then(Value::as_str).unwrap_or_default();
            Some(value.trim()).filter(|value| !value.is_empty())
        };
        let list = |name: &str| {
            let values = entry.get(name).and_then(Value::as_array).into_iter();
            values
                .flatten()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let kind = text("sourceType").map(str::to_lowercase);
        let remote = match (kind.as_deref(), text("url")) {
            (Some("local"), _) | (_, None) => None,
            (Some("network" | "github" | "gitlab" | "bitbucket" | "azure-devops"), url) => url,
            (_, Some(url)) => Some(url).filter(|url| is_address(url)),
        };
        let source = match remote {
            Some(url) => {
                let host = Url::parse(url).ok();
                let host = host.as_ref().and_then(Url::host_str).unwrap_or_default();
                let on = |name: &str, host_name: &str| {
                    kind.as_deref() == Some(name) || host.ends_with(host_name)
                };
                let token_user = if on("gitlab", "gitlab.com") {
                    "oauth2"
                } else if on("bitbucket", "bitbucket.org") {
                    "x-token-auth"
                } else {
                    "x-access-token"
                };
                let credentials = match text("authType") {
                    Some("token") => text("authToken")
                        .map(|token| (text("authUsername").unwrap_or(token_user), token)),
                    Some("basic") => text("authUsername").zip(text("authPassword")),
                    _ => None,
                };
                Source::Remote {
                    url: url.to_owned(),
                    branch: text("branch").map(str::to_owned),
                    credentials: credentials.map(|(user, secret)| (user.into(), secret.into())),
                }
            }
            None => Source::Local(text("localPath").or(text("url"))?.to_owned()),
        };
        let extensions = list("includeExtensions")
            .into_iter()
            .map(|extension| format!(".{}", extension.trim_start_matches('.').to_lowercase()))
            .collect();
        Some(Self {
            id: text("id")?.to_owned(),
            source,
            filter: Filter {
                extensions,
                excluded: list("excludeDirs"),
            },
        })
    }

    /// One of the [`BUILT_IN`] repositories.
    fn is_built_in(&self) -> bool {
        match &self.source {
            Source::Local(path) => BUILT_IN.contains(&(self.id.as_str(), path.as_str())),
            Source::Remote { .. } => false,
        }
    }

    /// A digest of what selects the files, without the credentials.
    fn config(&self) -> String {
        let (address, branch) = match &self.source {
            Source::Local(path) => (path, None),
            Source::Remote { url, branch, .. } => (url, branch.as_deref()),
        };
        let Filter {
            extensions,
            excluded,
        } = &self.filter;
        let parts = format!("{INDEX_VERSION} {address:?} {branch:?} {extensions:?} {excluded:?}");
        hex(digest(&SHA256, parts.as_bytes()).as_ref())
    }

    /// Reads the files. `known` is the revision in the index. The error says
    /// why it is not possible and holds no secrets.
    pub async fn read(
        &self,
        state: &ServerState,
        known: Option<&Revision>,
    ) -> Result<Content, String> {
        let (files, revision) = match &self.source {
            Source::Local(path) => {
                let root = resolve_local(&state.config.ai.repository_roots, path)
                    .ok_or("the directory does not exist or is not in LOCAL_REPOSITORY_ROOTS")?;
                let filter = self.filter.clone();
                let files = tokio::task::spawn_blocking(move || read_local(&root, &filter));
                let files = files.await.map_err(|_| "it could not be read")??;
                (files, None)
            }
            Source::Remote {
                url,
                branch,
                credentials,
            } => {
                let remote = remote(url, branch.as_deref(), credentials.as_ref())?;
                let head = remote.head(state).await?;
                let revision = Revision {
                    commit: head.commit.clone(),
                    config: self.config(),
                };
                if known == Some(&revision) {
                    return Ok(Content::Unchanged);
                }
                let files = remote.files(state, &head, self.filter.clone()).await?;
                (files, Some(revision))
            }
        };
        let files = files
            .into_iter()
            .map(|(path, content)| SourceFile {
                repository: self.id.clone(),
                path,
                content,
            })
            .collect();
        Ok(Content::Files(files, revision))
    }

    /// Tries to reach the repository. Returns the path or the commit, or why it
    /// is not possible. Without credentials, it takes the stored ones of the
    /// same address.
    pub async fn check(mut self, state: &ServerState) -> Result<Result<String, String>, HttpError> {
        let (url, branch, credentials) = match &mut self.source {
            Source::Local(path) => {
                let path = resolve_local(&state.config.ai.repository_roots, path);
                let path = path.map(|path| path.to_string_lossy().into_owned());
                return Ok(path.ok_or_else(String::new));
            }
            Source::Remote {
                url,
                branch,
                credentials,
            } => (url, branch.as_deref(), credentials),
        };
        if credentials.is_none() {
            let stored = configured(state, DEFAULT_PROJECT_ID).await?.into_iter();
            *credentials = stored
                .filter_map(|repository| match repository.source {
                    Source::Remote {
                        url, credentials, ..
                    } => Some((url, credentials)),
                    Source::Local(_) => None,
                })
                .find_map(|(other, credentials)| credentials.filter(|_| other == *url));
        }
        let remote = match remote(url, branch, credentials.as_ref()) {
            Ok(remote) => remote,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(remote.head(state).await.map(|head| head.commit))
    }

    /// The directory of a local repository, or `None` for a remote one.
    pub fn local(&self) -> Option<(&str, &Filter)> {
        match &self.source {
            Source::Local(path) => Some((path, &self.filter)),
            Source::Remote { .. } => None,
        }
    }
}

fn remote(
    url: &str,
    branch: Option<&str>,
    credentials: Option<&(String, String)>,
) -> Result<Remote, String> {
    let url = Url::parse(url)
        .ok()
        .filter(|url| url.scheme() == "https" && url.username().is_empty())
        .filter(|url| url.password().is_none())
        .ok_or("the URL must use HTTPS without embedded credentials")?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._/-".contains(c);
    if branch.is_some_and(|branch| branch.len() > 255 || !branch.chars().all(allowed)) {
        return Err("the branch name has unsupported characters".into());
    }
    let authorization = credentials.and_then(|(user, secret)| {
        let encoded = STANDARD.encode(format!("{user}:{secret}"));
        let mut value = HeaderValue::from_str(&format!("Basic {encoded}")).ok()?;
        value.set_sensitive(true);
        Some(value)
    });
    Ok(Remote {
        url,
        branch: branch.map(str::to_owned),
        authorization,
    })
}

/// The real path of a directory inside one of the allowed roots.
pub fn resolve_local(roots: &[PathBuf], path: &str) -> Option<PathBuf> {
    let path = path.trim();
    if path.is_empty() || is_address(path) {
        return None;
    }
    let base = std::env::current_dir().ok()?;
    let target = base.join(path).canonicalize().ok()?;
    let allowed = roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .any(|root| target.starts_with(root));
    (allowed && target.is_dir()).then_some(target)
}

/// Calls `visit` for each file that passes the filter. Links are not followed:
/// they could lead out of the allowed directories.
fn walk(
    root: &Path,
    filter: &Filter,
    mut visit: impl FnMut(String, &Path) -> Result<(), String>,
) -> Result<(), String> {
    let mut directories = vec![(String::new(), root.to_owned())];
    while let Some((prefix, directory)) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() && filter.enters(&name) {
                directories.push((format!("{prefix}{name}/"), entry.path()));
            } else if kind.is_file() && filter.takes(&name) {
                visit(format!("{prefix}{name}"), &entry.path())?;
            }
        }
    }
    Ok(())
}

fn read_local(root: &Path, filter: &Filter) -> Result<Vec<(String, String)>, String> {
    let mut selection = Selection::default();
    let mut files = Vec::new();
    walk(root, filter, |path, file| {
        let size = fs::metadata(file).map_or(0, |metadata| metadata.len());
        if size < Filter::MAX_FILE_BYTES as u64
            && let Ok(data) = fs::read(file)
            && let Some(text) = selection.add(&data)?
        {
            files.push((path, text));
        }
        Ok(())
    })?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// The text that a file of a local repository has now, or `None` when there is
/// none that may be read: it is gone, the filter leaves it out, it is large,
/// binary, not inside the directory or behind a link. `root` comes from
/// [`resolve_local`], and `path` is relative to it, with `/`.
pub fn read_current(root: &Path, filter: &Filter, path: &str) -> Option<String> {
    let mut file = root.to_owned();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let last = parts.peek().is_none();
        // One plain name: no step may leave the directory.
        let mut components = Path::new(part).components();
        let plain = matches!(components.next(), Some(Component::Normal(name)) if name == part);
        let taken = if last {
            filter.takes(part)
        } else {
            filter.enters(part)
        };
        if !plain || components.next().is_some() || !taken {
            return None;
        }
        file.push(part);
        // A link is neither a file nor a directory here.
        let kind = fs::symlink_metadata(&file).ok()?.file_type();
        let expected = if last { kind.is_file() } else { kind.is_dir() };
        if !expected {
            return None;
        }
    }
    let limit = Filter::MAX_FILE_BYTES;
    let mut data = Vec::new();
    let opened = fs::File::open(&file).ok()?;
    opened.take(limit as u64).read_to_end(&mut data).ok()?;
    let text = !data.is_empty() && data.len() < limit && !data.contains(&0);
    text.then(|| String::from_utf8_lossy(&data).into_owned())
}

/// The names, sizes and times of the files of a local repository. The same
/// value means that nothing has changed.
pub fn fingerprint(root: &Path, filter: &Filter) -> String {
    let mut files = Vec::new();
    let _ = walk(root, filter, |path, file| {
        if let Ok(metadata) = fs::metadata(file) {
            let changed = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((path, metadata.len(), changed));
        }
        Ok(())
    });
    files.sort();
    hex(digest(&SHA256, format!("{files:?}").as_bytes()).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::Directory;
    use serde_json::json;

    fn parse(value: Value) -> Option<Repository> {
        Repository::parse(value.as_object().unwrap())
    }

    #[test]
    fn local_files_are_read_without_links_and_excluded_directories() {
        let directory = Directory::new();
        for (path, content) in [
            ("src/a.rs", "fn a() {}"),
            ("src/deep/b.TS", "let b"),
            ("src/image.png", "x"),
            ("src/empty.rs", ""),
            ("src/binary.rs", "a\0b"),
            ("node_modules/c.js", "c"),
            ("generated/d.rs", "d"),
            (".env.json", "e"),
        ] {
            directory.write(path, content);
        }
        directory.write("../outside.rs", "secret");
        #[cfg(unix)]
        for (target, link) in [("../outside.rs", "link.rs"), ("..", "up")] {
            std::os::unix::fs::symlink(directory.path().join(target), directory.path().join(link))
                .unwrap();
        }
        let root = directory.path().to_str().unwrap().to_owned();
        let repository = parse(json!({
            "id": "app", "localPath": root, "excludeDirs": ["generated"]
        }))
        .unwrap();
        let (path, filter) = repository.local().unwrap();
        let files = read_local(Path::new(path), filter).unwrap();
        let paths: Vec<_> = files.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, [".env.json", "src/a.rs", "src/deep/b.TS"]);

        let before = fingerprint(directory.path(), filter);
        directory.write("generated/e.rs", "e");
        assert_eq!(fingerprint(directory.path(), filter), before);
        directory.write("src/a.rs", "fn changed() {}");
        assert_ne!(fingerprint(directory.path(), filter), before);

        let roots = [directory.path().to_owned()];
        let resolve = |path: &str| resolve_local(&roots, path).is_some();
        assert!(resolve(&root) && resolve(&format!("{root}/src")));
        assert!(!resolve(&format!("{root}/..")) && !resolve(&format!("{root}/src/a.rs")));
        assert!(!resolve(&format!("{root}/up")) && !resolve("") && !resolve("https://a.test/b"));
    }

    #[test]
    fn only_files_inside_the_repository_are_read_again() {
        let directory = Directory::new();
        directory.write("src/a.rs", "fn a() {}");
        directory.write("src/binary.rs", "a\0b");
        directory.write("node_modules/c.js", "c");
        directory.write("../outside.rs", "secret");
        #[cfg(unix)]
        for (target, link) in [("../outside.rs", "link.rs"), ("..", "up")] {
            std::os::unix::fs::symlink(directory.path().join(target), directory.path().join(link))
                .unwrap();
        }
        let filter = Filter::default();
        let read = |path: &str| read_current(directory.path(), &filter, path);
        assert_eq!(read("src/a.rs").as_deref(), Some("fn a() {}"));
        let outside = directory.path().parent().unwrap().join("outside.rs");
        for path in [
            "../outside.rs",
            "src/../../outside.rs",
            outside.to_str().unwrap(),
            "link.rs",
            "up/outside.rs",
            "./src/a.rs",
            "src//a.rs",
            "src",
            "src/a.rs/x.rs",
            "src/binary.rs",
            "node_modules/c.js",
            "src/missing.rs",
            "",
        ] {
            assert_eq!(read(path), None, "{path}");
        }
    }

    #[test]
    fn the_kind_of_a_repository_follows_its_address() {
        let source = |value: Value| match parse(value).map(|repository| repository.source) {
            None => "none".to_owned(),
            Some(Source::Local(path)) => format!("local {path}"),
            Some(Source::Remote {
                url, credentials, ..
            }) => format!("{url} {credentials:?}"),
        };
        for (entry, expected) in [
            (
                json!({"id": "a", "url": "backend/src"}),
                "local backend/src",
            ),
            (json!({"id": "a"}), "none"),
            (json!({"localPath": "src"}), "none"),
            (
                json!({"id": "a", "sourceType": "local", "url": "https://git.example.test/a"}),
                "local https://git.example.test/a",
            ),
            (
                json!({"id": "a", "url": "https://gitlab.com/a", "authType": "token", "authToken": "t"}),
                r#"https://gitlab.com/a Some(("oauth2", "t"))"#,
            ),
            (
                json!({"id": "a", "url": "https://git.example.test/a", "authType": "basic", "authUsername": "u"}),
                "https://git.example.test/a None",
            ),
        ] {
            assert_eq!(source(entry), expected);
        }
        for url in [
            "http://a.test/b",
            "ssh://a.test/b",
            "git@a.test:b",
            "https://u:p@a.test/b",
        ] {
            assert!(remote(url, None, None).is_err(), "{url}");
        }
        assert!(remote("https://a.test/b", Some("feature/x-1"), None).is_ok());
        assert!(remote("https://a.test/b", Some("a b"), None).is_err());
    }
}
