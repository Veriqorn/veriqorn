//! The source repositories of a project and the files in them.

use super::{
    catalog::{MAX_SOURCE_BYTES, Revision, SourceFile},
    git::Remote,
    ignored::{self, Ignored},
    project_keys,
    secrets::{self, REPOSITORIES, Sealer},
};
use crate::server::{auth::project::DEFAULT_PROJECT_ID, error::HttpError, hex, state::ServerState};
use axum::http::HeaderValue;
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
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
const INDEX_VERSION: &str = "3";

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
        !EXCLUDED.contains(&name)
            && !self.excluded.iter().any(|excluded| excluded == name)
            && !ignored::is_secret_directory(name)
    }

    /// Whether a file with this path in the repository is one to index.
    pub fn takes_path(&self, path: &str) -> bool {
        let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut directories = directory.split('/').filter(|name| !name.is_empty());
        directories.all(|name| self.enters(name)) && self.takes(directory, name)
    }

    /// Whether to take a file. The names of its `directory` were checked before.
    pub fn takes(&self, directory: &str, name: &str) -> bool {
        let extension = match name.rfind('.') {
            Some(position) if position > 0 => name[position..].to_lowercase(),
            _ => return false,
        };
        self.enters(name)
            && !ignored::is_secret(directory, name)
            && if self.extensions.is_empty() {
                EXTENSIONS.contains(&extension.as_str())
            } else {
                self.extensions.contains(&extension)
            }
    }
}

impl Selection {
    /// The text of a file, or `None` when the file is empty, large or binary, or
    /// holds secrets.
    pub fn add(&mut self, data: &[u8]) -> Result<Option<String>, String> {
        if data.is_empty() || data.len() >= Filter::MAX_FILE_BYTES || data.contains(&0) {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(data);
        if ignored::holds_secret(&text) {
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
        Ok(Some(text.into_owned()))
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

/// The repositories that the settings name for a project. A list of nothing but
/// the sources of the platform itself is none, except for the system project.
///
/// Bun reads only the setting of the project once it exists, and creates it by
/// itself from the one that the settings page writes. So a later change on the
/// page has no effect there. Here the setting that was changed last counts, see
/// [`choose`].
pub async fn configured(state: &ServerState, project: &str) -> Result<Vec<Repository>, HttpError> {
    let sealer = Sealer::new(state);
    named(state, project, |raw| sealer.reveal(REPOSITORIES, raw)).await
}

/// The same repositories without their credentials, for who only asks what may be
/// shown. It does not depend on the encryption key.
pub async fn known(state: &ServerState, project: &str) -> Result<Vec<Repository>, HttpError> {
    let entries = |raw: &str| Ok(secrets::without_credentials(REPOSITORIES, raw));
    named(state, project, entries).await
}

async fn named(
    state: &ServerState,
    project: &str,
    entries: impl Fn(&str) -> Result<Vec<Map<String, Value>>, HttpError>,
) -> Result<Vec<Repository>, HttpError> {
    let chosen = in_effect(state, project, entries).await?;
    Ok(chosen.map(|(_, list)| list).unwrap_or_default())
}

/// The setting that holds the list in use for the system project. The settings
/// page shows this one, so that it shows what gets indexed.
pub async fn key_in_effect(state: &ServerState) -> Result<Option<String>, HttpError> {
    let entries = |raw: &str| Ok(secrets::without_credentials(REPOSITORIES, raw));
    let chosen = in_effect(state, DEFAULT_PROJECT_ID, entries).await?;
    Ok(chosen.map(|(key, _)| key))
}

/// The list that counts for a project, and the setting that holds it.
async fn in_effect(
    state: &ServerState,
    project: &str,
    entries: impl Fn(&str) -> Result<Vec<Map<String, Value>>, HttpError>,
) -> Result<Option<(String, Vec<Repository>)>, HttpError> {
    let keys = project_keys(REPOSITORIES, project);
    let rows = state
        .db()
        .await?
        .query(
            r#"SELECT key::text, value FROM public.settings WHERE key = ANY($1)
               ORDER BY "updatedAt" DESC, array_position($1, key::text)"#,
            &[&keys],
        )
        .await?;
    let mut names: Vec<String> = Vec::new();
    let mut lists = Vec::new();
    for row in rows {
        names.push(row.get(0));
        let entries = entries(row.get(1))?;
        let mut seen = HashSet::new();
        let repositories: Vec<_> = entries
            .iter()
            .filter_map(Repository::parse)
            .filter(|repository| seen.insert(repository.id.clone()))
            .collect();
        lists.push(repositories);
    }
    let roots = &state.config.ai.repository_roots;
    let is_there = |repository: &Repository| match &repository.source {
        Source::Local(path) => resolve_local(roots, path).is_some(),
        Source::Remote { .. } => true,
    };
    let chosen = choose(&lists, project == DEFAULT_PROJECT_ID, is_there);
    Ok(chosen.map(|index| (names.swap_remove(index), lists.swap_remove(index))))
}

/// Picks one of the lists of the settings, which come newest first.
///
/// Bun stores a list of the sources of the platform when it finds nothing better,
/// so an older list of somebody counts before that one. Only the system project
/// may mean those sources. For it, Bun also wrote and read such a list after the
/// directories of the older one had gone: then the older one counts only if all of
/// its local directories are still there, or none of the newer one is.
fn choose(
    lists: &[Vec<Repository>],
    system: bool,
    is_there: impl Fn(&Repository) -> bool,
) -> Option<usize> {
    let mut built_in: Option<usize> = None;
    for (index, repositories) in lists.iter().enumerate() {
        if repositories.is_empty() {
            continue;
        }
        if repositories.iter().all(Repository::is_built_in) {
            built_in = built_in.or(Some(index));
            continue;
        }
        let newer_is_there = built_in.is_some_and(|newer| lists[newer].iter().any(&is_there));
        let replaced = system && newer_is_there && !repositories.iter().all(&is_there);
        if !replaced {
            return Some(index);
        }
    }
    built_in.filter(|_| system)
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

    /// Whether a file with this path may be in the index.
    pub fn takes(&self, path: &str) -> bool {
        self.filter.takes_path(path)
    }

    /// Tells whether two remote repositories are the same. All local ones count as
    /// one, because their files are looked for on the disk.
    pub fn address(&self) -> String {
        match &self.source {
            Source::Local(_) => "local".into(),
            Source::Remote { url, .. } => hex(digest(&SHA256, url.as_bytes()).as_ref()),
        }
    }

    /// A digest of what selects the files, without the credentials.
    pub fn config(&self) -> String {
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
                let local = Local::open(&state.config.ai.repository_roots, path, &self.filter)?;
                let read = tokio::task::spawn_blocking(move || {
                    // A change while the files are read must not count as read.
                    let fingerprint = local.fingerprint();
                    local.files().map(|files| (files, fingerprint))
                });
                let (files, commit) = read.await.map_err(|_| "it could not be read")??;
                let revision = Revision {
                    commit,
                    config: self.config(),
                    address: self.address(),
                };
                (files, Some(revision))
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
                    address: self.address(),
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

    /// Opens a local repository, or returns `None` for a remote one. It blocks for
    /// a short time.
    pub fn local(&self, roots: &[PathBuf]) -> Option<Result<Local, String>> {
        match &self.source {
            Source::Local(path) => Some(Local::open(roots, path, &self.filter)),
            Source::Remote { .. } => None,
        }
    }
}

/// The local repositories by their id. `None` is one that cannot be read, so
/// nobody knows which of its files are still there.
pub fn locals(repositories: &[Repository], roots: &[PathBuf]) -> HashMap<String, Option<Local>> {
    let local = |repository: &Repository| {
        let local = repository.local(roots)?;
        Some((repository.id.clone(), local.ok()))
    };
    repositories.iter().filter_map(local).collect()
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

/// A local repository whose directory is there.
pub struct Local {
    root: PathBuf,
    filter: Filter,
    /// The rules of the directories that were looked into, by their path. That is
    /// empty or has a `/` at the end.
    ignored: HashMap<String, Ignored>,
}

impl Local {
    fn open(roots: &[PathBuf], path: &str, filter: &Filter) -> Result<Self, String> {
        let root = resolve_local(roots, path)
            .ok_or("the directory does not exist or is not in LOCAL_REPOSITORY_ROOTS")?;
        let roots: Vec<_> = roots
            .iter()
            .filter_map(|root| root.canonicalize().ok())
            .collect();
        let may_read = |path: &Path| roots.iter().any(|root| path.starts_with(root));
        let ignored = Ignored::above(&root, may_read)?
            .enter(&root, "")?
            .ok_or("the directory cannot be read")?;
        Ok(Self {
            root,
            filter: filter.clone(),
            ignored: HashMap::from([(String::new(), ignored)]),
        })
    }

    /// Calls `visit` for each file that is to be indexed. Links are not followed:
    /// they could lead out of the allowed directories.
    fn walk(
        &self,
        mut visit: impl FnMut(String, &Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let rules = self.ignored[""].clone();
        let mut directories = vec![(String::new(), self.root.clone(), rules)];
        while let Some((prefix, directory, ignored)) = directories.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = format!("{prefix}{name}");
                if kind.is_dir() && self.filter.enters(&name) && !ignored.ignores(&path, true) {
                    // Nothing is read from a directory that cannot be listed, such
                    // as the data of a database, so its rules do not matter.
                    if fs::read_dir(entry.path()).is_err() {
                        continue;
                    }
                    let path = path + "/";
                    if let Some(inner) = ignored.enter(&entry.path(), &path)? {
                        directories.push((path, entry.path(), inner));
                    }
                } else if kind.is_file()
                    && self.filter.takes(&prefix, &name)
                    && !ignored.ignores(&path, false)
                {
                    visit(path, &entry.path())?;
                }
            }
        }
        Ok(())
    }

    fn files(&self) -> Result<Vec<(String, String)>, String> {
        let mut selection = Selection::default();
        let mut files = Vec::new();
        self.walk(|path, file| {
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

    /// The names, sizes and times of the files. The same value means that nothing
    /// has changed.
    pub fn fingerprint(&self) -> String {
        let mut files = Vec::new();
        let _ = self.walk(|path, file| {
            if let Ok(metadata) = fs::metadata(file) {
                let changed = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                files.push((path, metadata.len(), changed));
            }
            Ok(())
        });
        files.sort();
        hex(digest(&SHA256, format!("{files:?}").as_bytes()).as_ref())
    }

    /// The place of a file that would be indexed now. There is none when it is
    /// gone, ignored, left out by the filter, not inside the directory or behind a
    /// link. `path` is relative to the directory, with `/`.
    fn find(&mut self, path: &str) -> Option<PathBuf> {
        let mut file = self.root.clone();
        let mut prefix = String::new();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let last = parts.peek().is_none();
            // One plain name: no step may leave the directory.
            let mut components = Path::new(part).components();
            let plain = matches!(components.next(), Some(Component::Normal(name)) if name == part);
            let taken = if last {
                self.filter.takes(&prefix, part)
            } else {
                self.filter.enters(part)
            };
            if !plain || components.next().is_some() || !taken {
                return None;
            }
            file.push(part);
            // A link is neither a file nor a directory here.
            let kind = fs::symlink_metadata(&file).ok()?.file_type();
            let expected = if last { kind.is_file() } else { kind.is_dir() };
            let ignored = &self.ignored[&prefix];
            prefix.push_str(part);
            if !expected || ignored.ignores(&prefix, !last) {
                return None;
            }
            if !last {
                prefix.push('/');
                if !self.ignored.contains_key(&prefix) {
                    let inner = ignored.enter(&file, &prefix).ok()??;
                    self.ignored.insert(prefix.clone(), inner);
                }
            }
        }
        Some(file)
    }

    /// Whether the file is still one to index, also when its text has changed.
    pub fn has(&mut self, path: &str) -> bool {
        let file = self.find(path).and_then(|file| fs::metadata(file).ok());
        file.is_some_and(|file| (1..Filter::MAX_FILE_BYTES as u64).contains(&file.len()))
    }

    /// The text that a file has now, or `None` when there is none to index.
    pub fn read(&mut self, path: &str) -> Option<String> {
        let limit = Filter::MAX_FILE_BYTES;
        let mut data = Vec::new();
        let opened = fs::File::open(self.find(path)?).ok()?;
        opened.take(limit as u64).read_to_end(&mut data).ok()?;
        if data.is_empty() || data.len() >= limit || data.contains(&0) {
            return None;
        }
        let text = String::from_utf8_lossy(&data).into_owned();
        (!ignored::holds_secret(&text)).then_some(text)
    }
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
            (".eslintrc.json", "e"),
            (".env.json", "secret"),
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
        let roots = [directory.path().to_owned()];
        let local = repository.local(&roots).unwrap().unwrap();
        let files = local.files().unwrap();
        let paths: Vec<_> = files.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, [".eslintrc.json", "src/a.rs", "src/deep/b.TS"]);

        let before = local.fingerprint();
        directory.write("generated/e.rs", "e");
        assert_eq!(local.fingerprint(), before);
        directory.write("src/a.rs", "fn changed() {}");
        assert_ne!(local.fingerprint(), before);

        let resolve = |path: &str| resolve_local(&roots, path).is_some();
        assert!(resolve(&root) && resolve(&format!("{root}/src")));
        assert!(!resolve(&format!("{root}/..")) && !resolve(&format!("{root}/src/a.rs")));
        assert!(!resolve(&format!("{root}/up")) && !resolve("") && !resolve("https://a.test/b"));
    }

    /// A linked worktree and a submodule have a file in place of the directory
    /// `.git`.
    #[test]
    fn a_worktree_is_read() {
        let directory = Directory::new();
        directory.write(".git", "gitdir: ../elsewhere/.git/worktrees/w\n");
        directory.write("src/a.rs", "fn a() {}");
        let roots = [directory.path().to_owned()];
        let path = directory.path().to_str().unwrap();
        let mut local = Local::open(&roots, path, &Filter::default()).unwrap();
        assert_eq!(local.files().unwrap().len(), 1);
        assert_eq!(local.read("src/a.rs").as_deref(), Some("fn a() {}"));
    }

    /// Needs a user who is not root: root reads every directory.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_read_is_left_out() {
        use std::os::unix::fs::PermissionsExt;
        let directory = Directory::new();
        for path in ["a.rs", "closed/b.rs", "unlisted/c.rs", "unsearchable/d.rs"] {
            directory.write(path, "fn a() {}");
        }
        let set = |path: &str, mode: u32| {
            let mode = fs::Permissions::from_mode(mode);
            fs::set_permissions(directory.path().join(path), mode).unwrap();
        };
        let closed = [
            ("closed", 0o000),
            ("unlisted", 0o100),
            ("unsearchable", 0o600),
        ];
        closed.iter().for_each(|(path, mode)| set(path, *mode));
        if fs::read_dir(directory.path().join("closed")).is_ok() {
            eprintln!("Not checked: this user reads every directory");
            return;
        }
        let roots = [directory.path().to_owned()];
        let path = directory.path().to_str().unwrap();
        let opened = Local::open(&roots, path, &Filter::default());
        let found = opened.map(|mut local| {
            let again = local.read("unsearchable/d.rs");
            (local.files(), again)
        });
        closed.iter().for_each(|(path, _)| set(path, 0o700));
        let (files, again) = found.unwrap();
        assert_eq!(
            files.unwrap(),
            [("a.rs".to_owned(), "fn a() {}".to_owned())]
        );
        assert_eq!(again, None);

        // An ignore file that is there and cannot be read still stops all.
        directory.write("closed/.gitignore", "b.rs\n");
        set("closed/.gitignore", 0o000);
        let local = Local::open(&roots, path, &Filter::default()).unwrap();
        let reason = local.files().unwrap_err();
        assert!(reason.contains("closed/.gitignore"), "{reason}");
    }

    #[test]
    fn a_file_that_holds_a_secret_is_not_taken() {
        let directory = Directory::new();
        let line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let key = format!(concat!("-----BEGIN ", "PRIVATE KEY-----\n{}\n"), line);
        directory.write(
            "deploy/account.json",
            json!({"private_key": key}).to_string(),
        );
        directory.write("src/a.rs", "fn a() {}");
        let roots = [directory.path().to_owned()];
        let path = directory.path().to_str().unwrap();
        let mut local = Local::open(&roots, path, &Filter::default()).unwrap();
        assert_eq!(local.files().unwrap().len(), 1);
        assert_eq!(local.read("deploy/account.json"), None);
        // A file that gets a secret after it was indexed.
        directory.write("src/a.rs", format!("const KEY: &str = \"{key}\";"));
        assert_eq!(local.read("src/a.rs"), None);
    }

    #[test]
    fn a_newer_built_in_list_replaces_one_whose_directories_have_gone() {
        let list = |entries: &[(&str, &str)]| -> Vec<Repository> {
            let parse = |(id, path): &(&str, &str)| parse(json!({"id": id, "localPath": path}));
            entries.iter().map(|entry| parse(entry).unwrap()).collect()
        };
        let built_in = || list(&[("backend-src", "backend/src"), ("test-suite", "test")]);
        let old = || list(&[("old-backend", "gone/src"), ("test-suite", "test")]);
        let custom = || list(&[("app", "app/src"), ("test-suite", "test")]);
        let remote = || {
            let entry = json!({"id": "web", "url": "https://git.example.test/web"});
            vec![parse(entry).unwrap()]
        };
        let chosen = |lists: Vec<Vec<Repository>>, system: bool, there: &[&str]| {
            let is_there = |repository: &Repository| match &repository.source {
                Source::Local(path) => there.contains(&path.as_str()),
                Source::Remote { .. } => true,
            };
            let chosen = choose(&lists, system, is_there).map(|index| &lists[index]);
            let ids: Vec<_> = chosen
                .into_iter()
                .flatten()
                .map(|repository| repository.id.as_str())
                .collect();
            ids.join(" ")
        };
        let all = ["backend/src", "test", "app/src"];
        let platform = "backend-src test-suite";
        // What Bun wrote once the directories of the older list were gone.
        assert_eq!(chosen(vec![built_in(), old()], true, &all), platform);
        // A list that somebody saved and that Bun did not have to replace.
        assert_eq!(
            chosen(vec![built_in(), custom()], true, &all),
            "app test-suite"
        );
        assert_eq!(chosen(vec![built_in(), remote()], true, &all), "web");
        assert_eq!(chosen(vec![built_in(), old(), remote()], true, &all), "web");
        // The newest list counts when somebody made it, whatever is there.
        assert_eq!(
            chosen(vec![old(), built_in()], true, &all),
            "old-backend test-suite"
        );
        // Without the sources of the platform the older list is all that there is.
        assert_eq!(
            chosen(vec![built_in(), old()], true, &[]),
            "old-backend test-suite"
        );
        // Another project never means the sources of the platform.
        assert_eq!(
            chosen(vec![built_in(), old()], false, &all),
            "old-backend test-suite"
        );
        assert_eq!(chosen(vec![built_in()], false, &all), "");
        assert_eq!(chosen(vec![built_in()], true, &[]), platform);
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
        let roots = [directory.path().to_owned()];
        let path = directory.path().to_str().unwrap();
        let mut local = Local::open(&roots, path, &Filter::default()).unwrap();
        assert!(local.has("src/a.rs"));
        let mut read = |path: &str| local.read(path);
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
