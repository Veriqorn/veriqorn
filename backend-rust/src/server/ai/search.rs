//! Finds evidence in the source index of a project.
//!
//! The first way looks for lines that contain the identifiers or the words of
//! the query, and prefers definitions, named files and frames of a stack trace.
//! When no line contains them, it looks for a word with a typing mistake.
//!
//! When it finds nothing, the second way ranks whole chunks of the files by
//! their words. `VERIQORN_AI_SEARCH_ENGINE=legacy` leaves only the second.
//!
//! Both read local repositories as they are now, and only their indexed files. A
//! file that is gone, ignored or excluded since is never found.

use super::{
    catalog::{self, CHUNK_STEP, Catalog, MAX_SOURCE_BYTES, SourceFile, chunks},
    prefix,
    repositories::{self, Local},
    to_fixed,
};
use crate::{
    index_path_hints::{matches_path, path_hint_bonus},
    index_tokens::tokenize,
    retrieval_path_hints::path_hint_boost,
    retrieval_symbol_hints::symbol_hint_bonus,
    server::{
        auth::project::DEFAULT_PROJECT_ID, error::HttpError, state::ServerState, timestamps::now,
    },
};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const MAX_RESULTS: usize = 50;
const MAX_TERMS: usize = 24;
const MAX_SYMBOLS: usize = 12;
const MAX_LINES_PER_FILE: usize = 24;
/// A longer query is cut: it is a stack trace or a mistake.
const MAX_QUERY: usize = 20_000;
/// Searches that run at the same time. Each one keeps a processor busy.
const PARALLEL: usize = 4;
/// How long a search reads local files again. Of the rest it reads what it finds.
const REFRESH: Duration = Duration::from_secs(2);
/// How often it searches again because a file that it found has changed.
const MAX_ROUNDS: usize = 4;
/// How long it looks for a word with a typing mistake.
const FUZZY: Duration = Duration::from_millis(200);
const MAX_FUZZY: usize = 32;
const MAX_FUZZY_PER_FILE: usize = 4;
/// Shorter words have too many neighbours, longer ones are no words.
const FUZZY_LENGTHS: std::ops::RangeInclusive<usize> = 5..=64;

#[derive(Clone, Default)]
pub struct Query {
    pub text: String,
    /// From 1 to 50. The default is 10.
    pub top_k: Option<usize>,
    pub path_prefixes: Vec<String>,
    /// Paths that the evidence is likely to be in.
    pub path_hints: Vec<String>,
    /// Identifiers to look for before the words of the text.
    pub symbol_hints: Vec<String>,
    /// All repositories when empty.
    pub repositories: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Evidence {
    pub repository: String,
    pub path: String,
    pub snippet: String,
    pub chunk_index: usize,
    /// Compared with the best result, which has 1.
    pub relevance: f64,
    /// The first and the last line of the snippet. Only for a match of lines.
    pub lines: Option<(usize, usize)>,
}

impl Evidence {
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "filePath": self.path,
            "snippet": self.snippet,
            "chunkIndex": self.chunk_index,
            "relevanceScore": self.relevance,
            "repositoryId": self.repository,
        });
        if let Some((start, end)) = self.lines {
            value["startLine"] = start.into();
            value["endLine"] = end.into();
        }
        value
    }
}

pub struct Found {
    pub items: Vec<Evidence>,
    pub chunks_searched: usize,
    /// `lines` or `legacy`.
    pub engine: &'static str,
    /// Nothing was found by lines.
    pub fallback: bool,
}

impl Found {
    pub fn to_json(&self) -> Value {
        let items: Vec<_> = self.items.iter().map(Evidence::to_json).collect();
        let mut value = json!({
            "status": if items.is_empty() { "empty" } else { "ok" },
            "items": items,
            "generatedAt": now(),
            "totalChunksSearched": self.chunks_searched,
            "engine": self.engine,
        });
        if self.fallback {
            value["fallbackReason"] = "no-line-matches".into();
        }
        value
    }
}

/// What the diagnostics report about this process.
pub struct Counters {
    totals: Mutex<Totals>,
    slots: Arc<Semaphore>,
}

#[derive(Clone, Copy, Default)]
struct Totals {
    searches: u64,
    by_lines: u64,
    fallbacks: u64,
    milliseconds: f64,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            totals: Mutex::default(),
            slots: Arc::new(Semaphore::new(PARALLEL)),
        }
    }
}

/// Searches the index of a project. The caller checks the access to it.
pub async fn search(state: &ServerState, project: &str, query: Query) -> Result<Found, HttpError> {
    let started = Instant::now();
    let counters = &state.ai.searches;
    let slot = counters.slots.clone().acquire_owned().await;
    let slot = slot.map_err(HttpError::internal)?;
    let by_lines = state.config.ai.search_lines;
    let index = catalog::with_repositories(state, project).await?;
    let (catalog, repositories) = index.unwrap_or_default();
    let roots = state.config.ai.repository_roots.clone();
    let found = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        let locals = repositories::locals(&repositories, &roots);
        let mut files = Files::new(&catalog, locals);
        files.refresh(&query, REFRESH);
        files.search(&query, by_lines)
    })
    .await
    .map_err(HttpError::internal)?;
    let mut totals = counters
        .totals
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    totals.searches += 1;
    totals.by_lines += u64::from(by_lines);
    totals.fallbacks += u64::from(found.fallback);
    totals.milliseconds += started.elapsed().as_secs_f64() * 1000.0;
    Ok(found)
}

pub async fn diagnostics(state: &ServerState) -> Result<Value, HttpError> {
    let totals = *state
        .ai
        .searches
        .totals
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let summary = catalog::summary(&**state.db().await?, DEFAULT_PROJECT_ID).await?;
    Ok(json!({
        "searches": totals.searches,
        "lineSearches": totals.by_lines,
        "fallbacks": totals.fallbacks,
        "averageLatencyMs": to_fixed(totals.milliseconds / totals.searches.max(1) as f64, 1),
        "chunksInMemory": state.ai.catalogs.chunks_in_memory().await,
        "lastGeneratedAt": summary.map(|summary| summary.generated_at),
        "configuredEngine": if state.config.ai.search_lines { "lines" } else { "legacy" },
    }))
}

/// The indexed files that have changed since, by their position in the catalog.
/// `None` is a file that cannot be read any more.
type Changed = HashMap<usize, Option<SourceFile>>;

fn selected(query: &Query, file: &SourceFile) -> bool {
    let repository = query.repositories.is_empty() || query.repositories.contains(&file.repository);
    let mut prefixes = query.path_prefixes.iter();
    repository
        && (query.path_prefixes.is_empty() || prefixes.any(|start| file.path.starts_with(start)))
}

/// The files of an index, and what is known about them now.
struct Files<'a> {
    catalog: &'a Catalog,
    locals: HashMap<String, Option<Local>>,
    /// Whether a file was read, by its position in the catalog.
    checked: Vec<bool>,
    changed: Changed,
}

impl<'a> Files<'a> {
    fn new(catalog: &'a Catalog, locals: HashMap<String, Option<Local>>) -> Self {
        Self {
            catalog,
            locals,
            checked: vec![false; catalog.files.len()],
            changed: Changed::new(),
        }
    }

    /// Reads a file of a local repository. `false` when it is as it was indexed or
    /// was read before.
    fn has_changed(&mut self, position: usize) -> bool {
        if std::mem::replace(&mut self.checked[position], true) {
            return false;
        }
        let file = &self.catalog.files[position];
        let Some(local) = self.locals.get_mut(&file.repository) else {
            return false;
        };
        let content = local.as_mut().and_then(|local| local.read(&file.path));
        if content.as_ref() == Some(&file.content) {
            return false;
        }
        let file = content.map(|content| SourceFile {
            repository: file.repository.clone(),
            path: file.path.clone(),
            content,
        });
        self.changed.insert(position, file);
        true
    }

    /// Reads the files that the query selects, as far as the time allows.
    fn refresh(&mut self, query: &Query, time: Duration) {
        let started = Instant::now();
        let mut bytes = 0;
        for (position, file) in self.catalog.files.iter().enumerate() {
            if bytes > MAX_SOURCE_BYTES || started.elapsed() > time {
                break;
            }
            if selected(query, file) && self.has_changed(position) {
                let new = self.changed[&position].as_ref();
                bytes += new.map_or(0, |file| file.content.len());
            }
        }
    }

    /// Searches until no file that was found has changed. After some rounds it
    /// leaves out those that have.
    fn search(&mut self, query: &Query, by_lines: bool) -> Found {
        let mut found = run(self.catalog, &self.changed, query, by_lines);
        // Where one file has changed there can be many. So it looks at more.
        let wide = Query {
            top_k: Some(MAX_RESULTS),
            ..query.clone()
        };
        for round in 1.. {
            let mut changed = HashSet::new();
            for item in &found.items {
                let is_source = |file: &SourceFile| {
                    file.path == item.path && file.repository == item.repository
                };
                let position = self.catalog.files.iter().position(is_source);
                if position.is_some_and(|position| self.has_changed(position)) {
                    changed.insert((item.repository.clone(), item.path.clone()));
                }
            }
            if changed.is_empty() || round == MAX_ROUNDS {
                let is_new = |item: &Evidence| {
                    changed.contains(&(item.repository.clone(), item.path.clone()))
                };
                found.items.retain(|item| !is_new(item));
                break;
            }
            found = run(self.catalog, &self.changed, &wide, by_lines);
        }
        found.items.truncate(results(query));
        found
    }
}

/// How many results a query asks for.
fn results(query: &Query) -> usize {
    query.top_k.unwrap_or(10).clamp(1, MAX_RESULTS)
}

fn run(catalog: &Catalog, changed: &Changed, query: &Query, by_lines: bool) -> Found {
    let text = prefix(&query.text, MAX_QUERY);
    let top_k = results(query);
    let indexed = catalog.files.iter().enumerate();
    let files: Vec<&SourceFile> = indexed
        .filter(|(_, file)| selected(query, file))
        .filter_map(|(position, file)| match changed.get(&position) {
            Some(changed) => changed.as_ref(),
            None => Some(file),
        })
        .collect();
    let chunks_searched = files.iter().map(|file| chunks(&file.content).len()).sum();
    let found = |items, engine, fallback| Found {
        items,
        chunks_searched,
        engine,
        fallback,
    };
    if !by_lines {
        return found(search_chunks(&files, text, query, top_k), "legacy", false);
    }
    let items = search_lines(&files, text, query, top_k);
    if items.is_empty() && chunks_searched > 0 {
        return found(search_chunks(&files, text, query, top_k), "legacy", true);
    }
    found(items, "lines", false)
}

/// The words of a text: whole identifiers and the words inside them, without
/// the ones that are in every file.
pub fn terms(text: &str) -> Vec<String> {
    const COMMON: &str = "a an and are as at be by can const do error exception export for from \
        function has in is it let not null of on or public return string test that the this throw \
        to undefined var void was with";
    let common: HashSet<&str> = COMMON.split_whitespace().collect();
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '$') {
        let word = word.trim_start_matches(char::is_numeric);
        let mut spaced = String::new();
        let mut previous = ' ';
        for character in word.chars() {
            let lower = previous.is_ascii_lowercase() || previous.is_ascii_digit();
            if lower && character.is_ascii_uppercase() {
                spaced.push(' ');
            }
            spaced.push(if matches!(character, '_' | '$') {
                ' '
            } else {
                character
            });
            previous = character;
        }
        for part in std::iter::once(word).chain(spaced.split_whitespace()) {
            let part = part.to_lowercase();
            if part.chars().count() > 2
                && !common.contains(part.as_str())
                && seen.insert(part.clone())
            {
                terms.push(part);
                if terms.len() == MAX_TERMS {
                    return terms;
                }
            }
        }
    }
    terms
}

fn is_symbol(text: &str) -> bool {
    let length = text.chars().count();
    let allowed = |c: char| c.is_alphanumeric() || "_$.-".contains(c);
    (2..=160).contains(&length) && text.chars().all(allowed)
}

fn is_identifier(text: &str) -> bool {
    let allowed = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.len() > 1 && !text.starts_with(char::is_numeric) && text.chars().all(allowed)
}

/// The extensions of files that a stack trace names.
const SOURCES: &[&str] = &[
    "js", "jsx", "cjs", "cjsx", "mjs", "mjsx", "ts", "tsx", "cts", "ctsx", "mts", "mtsx", "py",
    "go", "rs", "java", "kt", "cs", "rb", "php",
];
const MAX_HINTS: usize = 12;

/// The paths and the functions that a stack trace names, for the hints of a
/// [`Query`].
pub fn stack_hints(trace: &str) -> (Vec<String>, Vec<String>) {
    let (mut paths, mut symbols) = (Vec::new(), Vec::new());
    let add = |list: &mut Vec<String>, text: &str| {
        if list.len() < MAX_HINTS && !list.iter().any(|known| known == text) {
            list.push(text.to_owned());
        }
    };
    let mut previous = "";
    for word in trace.split(|c: char| c.is_whitespace() || "()'\"".contains(c)) {
        let path = word.match_indices('.').find_map(|(position, _)| {
            let rest = &word[position + 1..];
            let end = rest.find(|c: char| !c.is_ascii_alphanumeric());
            let extension = &rest[..end.unwrap_or(rest.len())];
            (position > 0 && SOURCES.contains(&extension))
                .then(|| &word[..position + 1 + extension.len()])
        });
        if let Some(path) = path {
            add(&mut paths, path);
        }
        if previous == "at" {
            let name = word.rsplit('.').next().unwrap_or(word);
            let name: String = name.chars().filter(|c| !"<>".contains(*c)).collect();
            if path.is_none() && is_identifier(&name) {
                add(&mut symbols, &name);
            }
        }
        if !word.is_empty() {
            previous = word;
        }
    }
    (paths, symbols)
}

/// The places that a stack trace names: `src/cart.ts:12:5`.
fn frames(text: &str) -> Vec<(&str, usize)> {
    let mut frames = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || c == '(' || c == ')') {
        for (position, _) in word.match_indices(':') {
            let path = &word[..position];
            let line = &word[position + 1..];
            let end = line
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(line.len());
            let known = path
                .rsplit_once('.')
                .is_some_and(|(name, extension)| !name.is_empty() && SOURCES.contains(&extension));
            if known && let Ok(line) = line[..end].parse::<usize>() {
                frames.push((path, line));
                break;
            }
        }
        if frames.len() == 50 {
            break;
        }
    }
    frames
}

/// Finds lines that contain one of several patterns, without regard to case.
struct Finder {
    /// In lower case, at least two bytes each.
    patterns: Vec<Vec<u8>>,
    /// The patterns by their first two bytes.
    starts: HashMap<[u8; 2], Vec<usize>>,
    first: [bool; 256],
}

impl Finder {
    fn new(patterns: &[String]) -> Self {
        let mut finder = Self {
            patterns: Vec::new(),
            starts: HashMap::new(),
            first: [false; 256],
        };
        for pattern in patterns {
            let pattern = pattern.to_lowercase().into_bytes();
            if let [a, b, ..] = pattern[..] {
                let index = finder.patterns.len();
                finder.starts.entry([a, b]).or_default().push(index);
                finder.first[usize::from(a)] = true;
                finder.patterns.push(pattern);
            }
        }
        finder
    }

    /// The numbers of the first matching lines, from zero. The text is ASCII or
    /// in lower case.
    fn lines(&self, text: &str) -> Vec<usize> {
        let bytes = text.as_bytes();
        let mut found = Vec::new();
        let (mut line, mut position) = (0, 0);
        while position + 1 < bytes.len() {
            let byte = bytes[position].to_ascii_lowercase();
            if byte == b'\n' {
                line += 1;
            } else if self.first[usize::from(byte)] {
                let key = [byte, bytes[position + 1].to_ascii_lowercase()];
                let rest = &bytes[position..];
                let matches = |index: &usize| {
                    let pattern = &self.patterns[*index];
                    rest.get(..pattern.len())
                        .is_some_and(|start| start.eq_ignore_ascii_case(pattern))
                };
                if self
                    .starts
                    .get(&key)
                    .is_some_and(|indexes| indexes.iter().any(matches))
                {
                    found.push(line);
                    if found.len() == MAX_LINES_PER_FILE {
                        break;
                    }
                    match rest.iter().position(|byte| *byte == b'\n') {
                        Some(end) => position += end,
                        None => break,
                    }
                    continue;
                }
            }
            position += 1;
        }
        found
    }
}

/// Whether a line declares something.
fn is_definition(line: &str) -> bool {
    const MODIFIERS: &[&str] = &[
        "export",
        "default",
        "pub",
        "async",
        "public",
        "private",
        "protected",
        "internal",
        "static",
        "final",
        "abstract",
        "override",
        "unsafe",
        "declare",
        "open",
        "suspend",
    ];
    const KEYWORDS: &[&str] = &[
        "fn",
        "function",
        "function*",
        "func",
        "fun",
        "def",
        "class",
        "interface",
        "type",
        "struct",
        "enum",
        "trait",
        "impl",
        "mod",
        "module",
        "namespace",
        "object",
        "record",
        "const",
        "create",
    ];
    line.split_whitespace()
        .map(|word| word.split('(').next().unwrap_or(word))
        .find(|word| !MODIFIERS.contains(word))
        .is_some_and(|word| KEYWORDS.contains(&word.to_lowercase().as_str()))
}

struct Candidate<'a> {
    file: &'a SourceFile,
    /// From zero.
    line: usize,
    score: u32,
    /// Where the found word starts, when the line has none of the patterns.
    column: usize,
}

/// Whether the words differ by at most `max` typing mistakes: a character that
/// is missing, added or wrong, or two that have changed places.
fn near(word: &[char], wanted: &[char], max: usize) -> bool {
    if word.len().abs_diff(wanted.len()) > max {
        return false;
    }
    let mut before = vec![0; wanted.len() + 1];
    let mut previous: Vec<usize> = (0..=wanted.len()).collect();
    let mut row = previous.clone();
    for i in 1..=word.len() {
        row[0] = i;
        for j in 1..=wanted.len() {
            let replaced = previous[j - 1] + usize::from(word[i - 1] != wanted[j - 1]);
            row[j] = replaced.min(previous[j] + 1).min(row[j - 1] + 1);
            let swapped =
                i > 1 && j > 1 && word[i - 1] == wanted[j - 2] && word[i - 2] == wanted[j - 1];
            if swapped {
                row[j] = row[j].min(before[j - 2] + 1);
            }
        }
        std::mem::swap(&mut before, &mut previous);
        previous.clone_from(&row);
    }
    previous[wanted.len()] <= max
}

/// The first lines with a word that is nearly `wanted`, and where it starts.
fn fuzzy_lines<'a>(files: &[&'a SourceFile], wanted: &str) -> Vec<(&'a SourceFile, usize, usize)> {
    let wanted: Vec<char> = wanted.to_lowercase().chars().collect();
    let mut found = Vec::new();
    if !FUZZY_LENGTHS.contains(&wanted.len()) {
        return found;
    }
    let max = if wanted.len() < 10 { 1 } else { 2 };
    let started = Instant::now();
    let part = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut word = Vec::new();
    for &file in files {
        if found.len() >= MAX_FUZZY || started.elapsed() > FUZZY {
            break;
        }
        let mut in_file = 0;
        for (line, content) in file.content.lines().enumerate() {
            let matched = content.split(|c| !part(c)).find(|candidate| {
                word.clear();
                word.extend(candidate.chars().flat_map(char::to_lowercase));
                near(&word, &wanted, max)
            });
            let Some(matched) = matched else {
                continue;
            };
            // `matched` is a part of `content`.
            let start = matched.as_ptr() as usize - content.as_ptr() as usize;
            found.push((file, line, content[..start].chars().count()));
            in_file += 1;
            if in_file == MAX_FUZZY_PER_FILE || found.len() == MAX_FUZZY {
                break;
            }
        }
    }
    found
}

fn search_lines(files: &[&SourceFile], text: &str, query: &Query, top_k: usize) -> Vec<Evidence> {
    let mut seen = HashSet::new();
    let symbols: Vec<String> = query
        .symbol_hints
        .iter()
        .filter(|symbol| is_symbol(symbol) && seen.insert(symbol.as_str()))
        .take(MAX_SYMBOLS)
        .map(|symbol| symbol.to_lowercase())
        .collect();
    let terms = terms(text);
    let patterns = if !symbols.is_empty() {
        symbols.clone()
    } else if is_identifier(text.trim()) {
        vec![text.trim().to_owned()]
    } else {
        terms.clone()
    };
    let finder = Finder::new(&patterns);
    let frames = frames(text);
    let mut candidates = Vec::new();
    for &file in files {
        // Lower case keeps the number of lines.
        let searched: Cow<'_, str> = if file.content.is_ascii() {
            Cow::Borrowed(&file.content)
        } else {
            Cow::Owned(file.content.to_lowercase())
        };
        // A stack frame is stronger evidence than any similarity of the text.
        let mut lines: Vec<(usize, u32)> = frames
            .iter()
            .filter(|(path, line)| *line > 0 && matches_path(&file.path, path))
            .map(|(_, line)| (line - 1, 100))
            .collect();
        lines.extend(finder.lines(&searched).into_iter().map(|line| (line, 0)));
        if lines.is_empty() {
            continue;
        }
        let hints = path_hint_bonus(&file.path, &query.path_hints);
        let starts = line_starts(&searched);
        for (line, bonus) in lines {
            let Some(content) = line_at(&searched, &starts, line) else {
                continue;
            };
            let lower = content.to_lowercase();
            let count = |words: &[String]| {
                let found = words.iter().filter(|word| lower.contains(word.as_str()));
                found.count() as u32
            };
            let definition = if bonus == 0 && is_definition(content) {
                5
            } else {
                0
            };
            let score = bonus + definition + hints + 2 * count(&terms) + 20 * count(&symbols);
            if score > 0 {
                candidates.push(Candidate {
                    file,
                    line,
                    score,
                    column: 0,
                });
            }
        }
    }
    // Exact evidence has priority: a similar word counts only without any.
    let similar = symbols
        .first()
        .or_else(|| terms.iter().find(|term| term.chars().count() > 5));
    if candidates.is_empty()
        && !patterns.is_empty()
        && let Some(wanted) = similar
    {
        for (file, line, column) in fuzzy_lines(files, wanted) {
            let score = 1 + path_hint_bonus(&file.path, &query.path_hints);
            candidates.push(Candidate {
                file,
                line,
                score,
                column,
            });
        }
    }
    candidates
        .sort_by(|a, b| (b.score, &a.file.path, a.line).cmp(&(a.score, &b.file.path, b.line)));
    let best = candidates.first().map_or(1, |candidate| candidate.score);
    let needles: Vec<&str> = symbols.iter().chain(&terms).map(String::as_str).collect();
    let mut selected: Vec<Evidence> = Vec::new();
    for candidate in candidates {
        let item = evidence(&candidate, best, &needles);
        let (start, end) = item.lines.unwrap_or_default();
        let overlaps = selected.iter().any(|other| {
            let (first, last) = other.lines.unwrap_or_default();
            other.repository == item.repository
                && other.path == item.path
                && first <= end
                && start <= last
        });
        if !overlaps {
            selected.push(item);
            if selected.len() == top_k {
                break;
            }
        }
    }
    selected
}

fn line_starts(text: &str) -> Vec<usize> {
    let after = text.match_indices('\n').map(|(position, _)| position + 1);
    std::iter::once(0).chain(after).collect()
}

fn line_at<'a>(text: &'a str, starts: &[usize], line: usize) -> Option<&'a str> {
    let start = *starts.get(line)?;
    let end = starts.get(line + 1).map_or(text.len(), |next| next - 1);
    Some(text[start..end].trim_end_matches('\r'))
}

/// The line with some lines around it, at most 500 UTF-16 units.
fn evidence(candidate: &Candidate<'_>, best: u32, needles: &[&str]) -> Evidence {
    let Candidate {
        file,
        line,
        score,
        column,
    } = *candidate;
    let starts = line_starts(&file.content);
    let at = |line| line_at(&file.content, &starts, line);
    let content = at(line).unwrap_or_default();
    let lower = content.to_lowercase();
    // The match must stay in the snippet, even in a long line.
    let column = needles
        .iter()
        .find_map(|needle| Some(lower[..lower.find(needle)?].chars().count()))
        .unwrap_or(column);
    let shown: String = content.chars().skip(column.saturating_sub(80)).collect();
    let before: Vec<_> = (line.saturating_sub(2)..line).filter_map(at).collect();
    let before = before.join("\n");
    let cut = before.chars().count().saturating_sub(100);
    let before: String = before.chars().skip(cut).collect();
    let first = if before.is_empty() {
        line + 1
    } else {
        line - before.matches('\n').count()
    };
    let mut text = before;
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&shown);
    for next in (line + 1..line + 6).filter_map(at) {
        text.push('\n');
        text.push_str(next);
    }
    let snippet = prefix(&text, 500).to_owned();
    let units = file.content[..starts[line]].encode_utf16().count();
    Evidence {
        repository: file.repository.clone(),
        path: file.path.clone(),
        chunk_index: units / CHUNK_STEP,
        relevance: f64::from(score) / f64::from(best),
        lines: Some((first, first + snippet.matches('\n').count())),
        snippet,
    }
}

/// Ranks chunks by the words they share with the query. A rare word counts more.
fn search_chunks(files: &[&SourceFile], text: &str, query: &Query, top_k: usize) -> Vec<Evidence> {
    let words = tokenize(text);
    if words.is_empty() {
        return Vec::new();
    }
    let positions: HashMap<&str, usize> = words
        .iter()
        .enumerate()
        .map(|(position, word)| (word.as_str(), position))
        .collect();
    let mut found_in = vec![0_usize; words.len()];
    let mut candidates = Vec::new();
    let mut total = 0;
    for &file in files {
        let path_boost = path_hint_boost(&file.path, &query.path_hints);
        for (index, range) in chunks(&file.content).into_iter().enumerate() {
            total += 1;
            let content = &file.content[range];
            let mut counts: Vec<(usize, u32)> = Vec::new();
            for token in tokenize(content) {
                if let Some(&position) = positions.get(token.as_str()) {
                    match counts.iter_mut().find(|(other, _)| *other == position) {
                        Some((_, count)) => *count += 1,
                        None => counts.push((position, 1)),
                    }
                }
            }
            for (position, _) in &counts {
                found_in[*position] += 1;
            }
            let boost = path_boost + symbol_hint_bonus(content, &query.symbol_hints);
            if boost > 0 || !counts.is_empty() {
                candidates.push((file, index, content, counts, boost));
            }
        }
    }
    let weights: Vec<f64> = words
        .iter()
        .map(|word| {
            let found = found_in[positions[word.as_str()]].max(1) as f64;
            (1.0 + (total as f64 - found + 0.5) / (found + 0.5)).ln()
        })
        .collect();
    let mut scored: Vec<_> = candidates
        .into_iter()
        .map(|(file, index, content, counts, boost)| {
            // A word that the query repeats counts each time.
            let score: f64 = words
                .iter()
                .zip(&weights)
                .filter_map(|(word, weight)| {
                    let position = positions[word.as_str()];
                    let (_, count) = counts.iter().find(|(other, _)| *other == position)?;
                    let count = f64::from(*count);
                    Some(count / (count + 1.2) * weight)
                })
                .sum();
            (file, index, content, score + f64::from(boost))
        })
        .collect();
    scored.sort_by(|a, b| b.3.total_cmp(&a.3));
    scored.truncate(top_k);
    let best = scored.first().map_or(1.0, |(_, _, _, score)| *score);
    scored
        .into_iter()
        .map(|(file, index, content, score)| Evidence {
            repository: file.repository.clone(),
            path: file.path.clone(),
            snippet: prefix(content, 800).to_owned(),
            chunk_index: index,
            relevance: score / best,
            lines: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::{repositories::Repository, testing::Directory};

    fn catalog() -> Catalog {
        let file = |repository: &str, path: &str, content: &str| SourceFile {
            repository: repository.into(),
            path: path.into(),
            content: content.into(),
        };
        Catalog {
            files: vec![
                file(
                    "app",
                    "src/cart.ts",
                    "import { tax } from './tax'\n\nexport function applyDiscount(total: number) {\n  return total - 5\n}\n\n// one\n// two\n// three\n// four\n// five\nconst x = applyDiscount(1)\n",
                ),
                file(
                    "app",
                    "src/tax.ts",
                    "export const tax = 5\n// the discount is elsewhere\n",
                ),
                file(
                    "docs",
                    "guide.md",
                    "# Скидка\r\n\r\nКак применить СКИДКУ к заказу 🚀\r\n",
                ),
            ],
            ..Catalog::default()
        }
    }

    fn find(query: Query) -> Vec<(String, Option<(usize, usize)>)> {
        let found = run(&catalog(), &Changed::new(), &query, true);
        assert_eq!((found.engine, found.fallback), ("lines", false));
        let items = found.items.into_iter();
        items.map(|item| (item.path, item.lines)).collect()
    }

    fn text(text: &str) -> Query {
        Query {
            text: text.into(),
            ..Query::default()
        }
    }

    #[test]
    fn definitions_named_files_and_stack_frames_come_first() {
        let lines = |start, end| Some((start, end));
        assert_eq!(
            find(text("applyDiscount")),
            [
                ("src/cart.ts".into(), lines(1, 8)),
                ("src/cart.ts".into(), lines(10, 13)),
            ]
        );
        let trace = "TypeError: boom\n    at applyDiscount (/srv/app/src/cart.ts:12:11)";
        assert_eq!(find(text(trace))[0], ("src/cart.ts".into(), lines(10, 13)));
        let hinted = Query {
            path_hints: vec!["src/tax.ts".into()],
            ..text("discount rules")
        };
        assert_eq!(find(hinted)[0].0, "src/tax.ts");
        let symbols = Query {
            symbol_hints: vec!["tax".into(), "no symbol".into()],
            ..text("discount rules")
        };
        assert_eq!(find(symbols)[0].0, "src/tax.ts");
    }

    #[test]
    fn words_of_every_alphabet_are_found() {
        assert_eq!(
            find(text("как работает скидка")),
            [("guide.md".into(), Some((1, 4)))]
        );
        let found = run(&catalog(), &Changed::new(), &text("скидку"), true);
        assert!(found.items[0].snippet.contains("СКИДКУ к заказу 🚀"));
        assert_eq!(found.items[0].relevance, 1.0);
        assert_eq!(
            terms("HTTPServer parse_user_id the ab 42nd"),
            ["httpserver", "parse_user_id", "parse", "user"]
        );
    }

    #[test]
    fn filters_limit_the_files() {
        let limited = |repositories: &[&str], prefixes: &[&str], top_k| {
            let list = |values: &[&str]| values.iter().map(|value| (*value).into()).collect();
            let query = Query {
                repositories: list(repositories),
                path_prefixes: list(prefixes),
                top_k: Some(top_k),
                ..text("discount скидка")
            };
            find(query).len()
        };
        assert_eq!(limited(&[], &[], 0), 1);
        assert_eq!(limited(&["docs"], &[], 10), 1);
        assert_eq!(limited(&["app"], &["src/tax"], 10), 1);
        let found = run(
            &catalog(),
            &Changed::new(),
            &Query {
                repositories: vec!["x".into()],
                ..text("tax")
            },
            true,
        );
        assert_eq!((found.items.len(), found.chunks_searched), (0, 0));
    }

    #[test]
    fn words_that_no_line_search_takes_fall_back_to_chunks() {
        // `const` is too common for the search by lines.
        let query = text("const, const");
        let found = run(&catalog(), &Changed::new(), &query, true);
        assert_eq!((found.engine, found.fallback), ("legacy", true));
        let paths = |found: Found| {
            found
                .items
                .into_iter()
                .map(|item| item.path)
                .collect::<Vec<_>>()
        };
        let expected = paths(run(&catalog(), &Changed::new(), &query, false));
        assert_eq!(paths(found), expected);
        assert_eq!(expected.len(), 2);
        assert!(
            run(&catalog(), &Changed::new(), &text("  "), true)
                .items
                .is_empty()
        );
        assert!(
            run(&Catalog::default(), &Changed::new(), &text("tax"), true)
                .items
                .is_empty()
        );
    }

    #[test]
    fn a_word_with_a_typing_mistake_is_found_when_nothing_else_is() {
        for query in ["aplyDiscount", "applyDiscuont", "appyDiscoutn"] {
            let found = run(&catalog(), &Changed::new(), &text(query), true);
            assert_eq!((found.engine, found.fallback), ("lines", false), "{query}");
            assert_eq!(found.items[0].path, "src/cart.ts", "{query}");
            assert!(found.items[0].snippet.contains("applyDiscount"), "{query}");
        }
        // Too many mistakes, and short words have none.
        for query in ["aplyDiscont_x", "tux"] {
            let found = run(&catalog(), &Changed::new(), &text(query), true);
            assert_eq!(found.engine, "legacy", "{query}");
        }
        let chars = |text: &str| text.chars().collect::<Vec<_>>();
        for (word, expected) in [("скидка", true), ("сикдка", true), ("скатка", false)]
        {
            assert_eq!(near(&chars(word), &chars("скидка"), 1), expected, "{word}");
        }
    }

    #[test]
    fn a_changed_file_is_searched_as_it_is_now() {
        let catalog = catalog();
        let mut changed = Changed::new();
        let new = SourceFile {
            repository: "app".into(),
            path: "src/cart.ts".into(),
            content: "export function renamedDiscount() {}\n".into(),
        };
        changed.insert(0, Some(new));
        changed.insert(1, None);
        let found = run(&catalog, &changed, &text("renamedDiscount"), true);
        assert_eq!(found.items.len(), 1);
        assert_eq!(found.items[0].lines, Some((1, 2)));
        // What the files do not hold now is not found, in neither way.
        for query in ["applyDiscount", "elsewhere"] {
            for by_lines in [true, false] {
                let found = run(&catalog, &changed, &text(query), by_lines);
                assert_eq!((found.items, found.engine), (vec![], "legacy"), "{query}");
            }
        }
    }

    /// A search has only some time to read files. What it finds is always checked.
    #[test]
    fn a_file_that_was_not_read_in_time_is_checked_when_it_is_found() {
        let directory = Directory::new();
        let names: Vec<_> = (0..20)
            .map(|number| format!("src/{number:02}.ts"))
            .collect();
        let indexed = |name: &String| SourceFile {
            repository: "app".into(),
            path: name.clone(),
            content: format!("export const oldMarker = '{name}'\n"),
        };
        let catalog = Catalog {
            repository_ids: vec!["app".into()],
            files: names.iter().map(indexed).collect(),
            ..Catalog::default()
        };
        directory.write(&names[1], "export const newMarker = 1\n");
        directory.write(&names[19], &catalog.files[19].content);
        let entry = json!({"id": "app", "localPath": directory.path()});
        let repository = Repository::parse(entry.as_object().unwrap()).unwrap();
        let roots = [directory.path().to_owned()];
        for by_lines in [true, false] {
            let search = |query: &str, top_k: usize| {
                let locals = repositories::locals(std::slice::from_ref(&repository), &roots);
                let query = Query {
                    top_k: Some(top_k),
                    ..text(query)
                };
                let found = Files::new(&catalog, locals).search(&query, by_lines);
                let items = found.items.into_iter();
                items.map(|item| item.path).collect::<Vec<_>>()
            };
            for top_k in [1, 10, 50] {
                assert_eq!(search("oldMarker", top_k), [&*names[19]], "{top_k}");
            }
        }
    }

    #[test]
    fn a_stack_trace_names_files_and_functions() {
        let trace = "Error: boom\n    at Cart.applyDiscount (/srv/app/src/cart.test.ts:12:5)\n    \
                     at async Object.<anonymous> (file:///srv/x.js:1:1)\n    at src/y.py:3";
        let (paths, symbols) = stack_hints(trace);
        assert_eq!(
            paths,
            ["/srv/app/src/cart.test.ts", "file:///srv/x.js", "src/y.py"]
        );
        assert_eq!(symbols, ["applyDiscount", "async"]);
    }

    #[test]
    fn stack_frames_are_read_from_a_trace() {
        let trace =
            "at f (webpack:///src/a.ts:3:7) b.py:12, C:\\x\\c.rs:9 http://h:80 d.ts:x .ts:4";
        assert_eq!(
            frames(trace),
            [("webpack:///src/a.ts", 3), ("b.py", 12), ("C:\\x\\c.rs", 9)]
        );
    }
}
