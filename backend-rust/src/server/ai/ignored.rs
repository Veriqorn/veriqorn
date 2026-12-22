//! What is never indexed: files that `.gitignore` names, and files that hold
//! secrets by their name or show one in their text.
//!
//! A local repository is often a working copy, and its authors keep builds and
//! secrets out of Git. Git applies the rules only to files that it does not track.
//! Here they count for every file. A remote repository has only tracked files.

use serde_json::Value;
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_RULES: u64 = 1024 * 1024;
/// A `.git` or `commondir` file holds one path.
const MAX_LINK: u64 = 4096;

fn no_rules(file: &str) -> String {
    format!("the ignore rules in {file} cannot be read or are larger than 1 MiB")
}

/// Why the rules of a file are not known.
enum Unread {
    /// Its directory cannot be searched, so nothing in it can be read at all.
    Directory,
    /// The file is there, but not its content.
    File,
}

/// Whether the error says that there is no such file. A part of its path can be a
/// file, as `.git` is in a linked worktree and in a submodule.
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The first `limit` bytes of a file and one more, if there is one.
fn start_of(file: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    fs::File::open(file)?
        .take(limit + 1)
        .read_to_end(&mut content)?;
    Ok(content)
}

/// Where Git keeps the rules of a repository that are not in the working copy. In
/// a linked worktree and in a submodule `.git` is a file that names the directory
/// of Git. That directory need not be there, as in a container that has only the
/// worktree.
fn exclude_file(top: &Path) -> Result<PathBuf, String> {
    let git = top.join(".git");
    let exclude = |directory: &Path| directory.join("info/exclude");
    if !fs::symlink_metadata(&git).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(exclude(&git));
    }
    // The path in a file of Git, or `None` when there is no such file.
    let link = |file: &Path, mark: &str| match start_of(file, MAX_LINK) {
        Ok(content) => Ok(String::from_utf8_lossy(&content)
            .strip_prefix(mark)
            .map(|path| path.trim().to_owned())),
        Err(error) if is_absent(&error) => Ok(None),
        Err(_) => Err(no_rules(".git")),
    };
    let Some(directory) = link(&git, "gitdir:")? else {
        return Ok(exclude(&git));
    };
    let directory = top.join(directory);
    // A linked worktree shares the rules of its repository.
    let common = link(&directory.join("commondir"), "")?;
    Ok(exclude(&match common {
        Some(common) => directory.join(common),
        None => directory,
    }))
}

/// One character of a pattern, or what stands for several.
#[derive(Debug, PartialEq)]
enum Part {
    One(char),
    Any,
    Set {
        negated: bool,
        ranges: Vec<(char, char)>,
        classes: Vec<String>,
    },
    /// `*`: any text without a `/`.
    Star,
    /// `**/`: no directory or several.
    Directories,
    /// `**` at the end.
    Everything,
}

impl Part {
    fn takes(&self, character: char) -> bool {
        match self {
            Self::One(expected) => *expected == character,
            Self::Any => character != '/',
            Self::Set {
                negated,
                ranges,
                classes,
            } => {
                let mut ranges = ranges.iter();
                let found = ranges.any(|(first, last)| (*first..=*last).contains(&character))
                    || classes.iter().any(|class| is_in_class(class, character));
                character != '/' && found != *negated
            }
            Self::Star | Self::Directories | Self::Everything => false,
        }
    }
}

const CLASSES: &[&str] = &[
    "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
    "upper", "xdigit",
];

fn is_in_class(class: &str, character: char) -> bool {
    match class {
        "alnum" => character.is_ascii_alphanumeric(),
        "alpha" => character.is_ascii_alphabetic(),
        "blank" => matches!(character, ' ' | '\t'),
        "cntrl" => character.is_ascii_control(),
        "digit" => character.is_ascii_digit(),
        "graph" => character.is_ascii_graphic(),
        "lower" => character.is_ascii_lowercase(),
        "print" => character.is_ascii_graphic() || character == ' ',
        "punct" => character.is_ascii_punctuation(),
        "space" => character.is_ascii_whitespace() || character == '\x0b',
        "upper" => character.is_ascii_uppercase(),
        "xdigit" => character.is_ascii_hexdigit(),
        _ => false,
    }
}

/// Reads a pattern. `None` when Git would match nothing with it.
fn parts(pattern: &str) -> Option<Vec<Part>> {
    let pattern: Vec<char> = pattern.chars().collect();
    let mut parts = Vec::new();
    let mut at = 0;
    while let Some(&character) = pattern.get(at) {
        let start = at;
        at += 1;
        let part = match character {
            '\\' => {
                at += 1;
                Part::One(*pattern.get(start + 1)?)
            }
            '?' => Part::Any,
            '[' => set(&pattern, &mut at)?,
            '*' => {
                while pattern.get(at) == Some(&'*') {
                    at += 1;
                }
                let whole = at - start > 1 && (start == 0 || pattern[start - 1] == '/');
                match pattern.get(at) {
                    None if whole => Part::Everything,
                    Some('/') if whole => {
                        at += 1;
                        Part::Directories
                    }
                    // For Git this is at least one directory.
                    Some('\\') if whole && pattern.get(at + 1) == Some(&'/') => {
                        at += 2;
                        parts.extend([Part::Star, Part::One('/')]);
                        Part::Directories
                    }
                    _ => Part::Star,
                }
            }
            other => Part::One(other),
        };
        parts.push(part);
    }
    Some(parts)
}

/// Reads the rest of a `[…]`. A `]` at its start is one of the characters.
fn set(pattern: &[char], at: &mut usize) -> Option<Part> {
    let negated = matches!(pattern.get(*at), Some('!' | '^'));
    *at += usize::from(negated);
    let (mut ranges, mut classes) = (Vec::new(), Vec::new());
    let mut previous = None;
    let first = *at;
    loop {
        let mut character = *pattern.get(*at)?;
        *at += 1;
        if character == ']' && *at > first + 1 {
            break;
        }
        let next = pattern.get(*at).copied();
        if character == '-'
            && let Some(start) = previous
            && next.is_some_and(|next| next != ']')
        {
            let mut end = next?;
            *at += 1;
            if end == '\\' {
                end = *pattern.get(*at)?;
                *at += 1;
            }
            ranges.push((start, end));
            previous = None;
            continue;
        }
        if character == '[' && next == Some(':') {
            let rest = &pattern[*at + 1..];
            let length = rest.iter().position(|character| *character == ']')?;
            if length > 0 && rest[length - 1] == ':' {
                let class: String = rest[..length - 1].iter().collect();
                if !CLASSES.contains(&class.as_str()) {
                    return None;
                }
                classes.push(class);
                *at += length + 2;
                previous = None;
                continue;
            }
        }
        if character == '\\' {
            character = next?;
            *at += 1;
        }
        ranges.push((character, character));
        previous = Some(character);
    }
    Some(Part::Set {
        negated,
        ranges,
        classes,
    })
}

/// Whether a pattern describes the whole text. A `*` takes as little as it can,
/// and only the last one ever has to take more.
fn is_match(parts: &[Part], text: &[char]) -> bool {
    let (mut part, mut at) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    let mut directories: Option<(usize, usize)> = None;
    loop {
        match parts.get(part) {
            None if at == text.len() => return true,
            Some(Part::Everything) => return true,
            Some(Part::Star) => {
                part += 1;
                star = Some((part, at));
                continue;
            }
            Some(Part::Directories) => {
                part += 1;
                directories = Some((part, at));
                star = None;
                continue;
            }
            Some(one) if text.get(at).is_some_and(|character| one.takes(*character)) => {
                part += 1;
                at += 1;
                continue;
            }
            _ => {}
        }
        if let Some((after, from)) = star
            && text.get(from).is_some_and(|character| *character != '/')
        {
            star = Some((after, from + 1));
            (part, at) = (after, from + 1);
        } else if let Some((after, from)) = directories
            && let Some(length) = text[from..].iter().position(|character| *character == '/')
        {
            directories = Some((after, from + length + 1));
            star = None;
            (part, at) = (after, from + length + 1);
        } else {
            return false;
        }
    }
}

struct Rule {
    parts: Vec<Part>,
    /// `!`: the files are not ignored after all.
    negated: bool,
    only_directories: bool,
    /// It describes a path from the directory of the file, not a name.
    is_path: bool,
}

impl Rule {
    fn parse(line: &str) -> Option<Self> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with('#') {
            return None;
        }
        let line = without_spaces(line);
        let (negated, line) = match line.strip_prefix('!') {
            Some(line) => (true, line),
            None => (false, line),
        };
        let (only_directories, line) = match line.strip_suffix('/') {
            Some(line) => (true, line),
            None => (false, line),
        };
        let pattern = line.strip_prefix('/').unwrap_or(line);
        Some(Self {
            parts: parts(pattern).filter(|parts| !parts.is_empty())?,
            negated,
            only_directories,
            is_path: line.contains('/'),
        })
    }
}

/// Without the spaces at the end, unless a `\` is in front of them.
fn without_spaces(line: &str) -> &str {
    let mut end = None;
    let mut characters = line.char_indices();
    while let Some((position, character)) = characters.next() {
        match character {
            ' ' => {
                end.get_or_insert(position);
            }
            '\\' => {
                characters.next();
                end = None;
            }
            _ => end = None,
        }
    }
    &line[..end.unwrap_or(line.len())]
}

/// The rules of one file.
struct Rules(Vec<Rule>);

impl Rules {
    fn parse(text: &str) -> Self {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        Self(text.split('\n').filter_map(Rule::parse).collect())
    }

    /// The last rule that fits decides.
    fn decide(&self, path: &[char], is_directory: bool) -> Option<bool> {
        let name = path.rsplit(|character| *character == '/').next()?;
        let mut rules = self.0.iter().rev();
        let rule = rules.find(|rule| {
            (is_directory || !rule.only_directories)
                && is_match(&rule.parts, if rule.is_path { path } else { name })
        });
        rule.map(|rule| !rule.negated)
    }

    /// `None` when there is no such file. Like Git, it does not follow a link.
    fn read(file: &Path) -> Result<Option<Self>, Unread> {
        match fs::symlink_metadata(file) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Ok(None),
            Err(error) if is_absent(&error) => return Ok(None),
            // To look at a file takes no right on it, only on its directories.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                return Err(Unread::Directory);
            }
            Err(_) => return Err(Unread::File),
        }
        match start_of(file, MAX_RULES) {
            Ok(content) if content.len() as u64 <= MAX_RULES => {
                Ok(Some(Self::parse(&String::from_utf8_lossy(&content))))
            }
            _ => Err(Unread::File),
        }
    }
}

/// The rules that count in one directory of a local repository.
#[derive(Clone, Default)]
pub struct Ignored {
    /// The path of the repository in its working copy, with a `/` at the end when
    /// it is not empty.
    place: Vec<char>,
    /// Each with the length of the path of its directory. The last ones count
    /// first.
    rules: Vec<(usize, Arc<Rules>)>,
}

impl Ignored {
    /// The rules above a repository. It can be a part of a working copy, whose
    /// directory has `.git`. Without one, the directories that `may_read` allows
    /// count.
    pub fn above(root: &Path, may_read: impl Fn(&Path) -> bool) -> Result<Self, String> {
        let has_git = |directory: &&Path| fs::symlink_metadata(directory.join(".git")).is_ok();
        let allowed = || root.ancestors().take_while(|path| may_read(path)).last();
        let top = root.ancestors().find(has_git).or_else(allowed);
        let mut ignored = Self::default();
        let mut directory = top.unwrap_or(root).to_owned();
        ignored.add(&exclude_file(&directory)?, ".git/info/exclude")?;
        let inside = root.strip_prefix(&directory).unwrap_or(Path::new(""));
        for part in inside {
            ignored.add(&directory.join(".gitignore"), "a .gitignore above it")?;
            directory.push(part);
            ignored.place.extend(part.to_string_lossy().chars());
            ignored.place.push('/');
        }
        Ok(ignored)
    }

    /// Adds the rules above the repository. To go on without them would show what
    /// they hide.
    fn add(&mut self, file: &Path, name: &str) -> Result<(), String> {
        if let Some(rules) = Rules::read(file).map_err(|_| no_rules(name))? {
            self.rules.push((self.place.len(), Arc::new(rules)));
        }
        Ok(())
    }

    /// The rules in a directory below. `path` is its path in the repository, empty
    /// or with a `/` at the end. `None` when nothing in the directory can be read,
    /// so it is to be left out.
    pub fn enter(&self, directory: &Path, path: &str) -> Result<Option<Self>, String> {
        let mut inner = self.clone();
        match Rules::read(&directory.join(".gitignore")) {
            Ok(Some(rules)) => {
                let length = self.place.len() + path.chars().count();
                inner.rules.push((length, Arc::new(rules)));
            }
            Ok(None) => {}
            Err(Unread::Directory) => return Ok(None),
            Err(Unread::File) => return Err(no_rules(&format!("{path}.gitignore"))),
        }
        Ok(Some(inner))
    }

    /// `path` is one in the repository, directly in the directory of these rules.
    pub fn ignores(&self, path: &str, is_directory: bool) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let path: Vec<char> = self.place.iter().copied().chain(path.chars()).collect();
        let mut rules = self.rules.iter().rev();
        rules
            .find_map(|(start, rules)| rules.decide(&path[*start..], is_directory))
            .unwrap_or(false)
    }
}

/// Directories in which programs keep credentials.
const SECRET_DIRECTORIES: &[&str] = &[
    ".auth", ".aws", ".azure", ".docker", ".gcloud", ".gnupg", ".kube", ".secrets", ".ssh",
];
/// The endings of keys, stores of keys, and states and variables of Terraform.
const SECRET_ENDINGS: &[&str] = &[
    "env", "gpg", "jks", "kdbx", "key", "keystore", "ovpn", "p12", "p8", "pem", "pfx", "ppk",
    "tfstate", "tfvars",
];
/// The endings of files that hold values. A `secrets.ts` is code that reads them.
const DATA_ENDINGS: &[&str] = &[
    "cfg",
    "conf",
    "config",
    "csv",
    "ini",
    "json",
    "json5",
    "jsonc",
    "properties",
    "toml",
    "txt",
    "xml",
    "yaml",
    "yml",
];
/// Such a word anywhere in the name of a file with values.
const SECRET_WORDS: &[&str] = &["credential", "credentials", "creds", "secret", "secrets"];
/// The whole name of a file with values, without anything but its letters.
const SECRET_NAMES: &[&str] = &[
    "accesskey",
    "accesskeys",
    "apikey",
    "apikeys",
    "kubeconfig",
    "localsettings",
    "passwd",
    "password",
    "passwords",
    "privatekey",
    "storagestate",
    "token",
];

/// Whether a program keeps its credentials in a directory with this name.
pub fn is_secret_directory(name: &str) -> bool {
    SECRET_DIRECTORIES.contains(&name.to_lowercase().as_str())
}

/// Whether the name of a file says that it holds secrets. `directory` is the path
/// of its directory in the repository.
pub fn is_secret(directory: &str, name: &str) -> bool {
    let lower = name.to_lowercase();
    let (stem, ending) = lower.rsplit_once('.').unwrap_or((&lower, ""));
    let environment = lower
        .strip_prefix(".env")
        .is_some_and(|rest| rest == "rc" || !rest.starts_with(char::is_alphanumeric));
    if environment || SECRET_ENDINGS.contains(&ending) {
        return true;
    }
    if !DATA_ENDINGS.contains(&ending) {
        return false;
    }
    // Such as `production.env.json` and `production.tfvars.json`.
    if stem
        .rsplit_once('.')
        .is_some_and(|(_, inner)| SECRET_ENDINGS.contains(&inner))
    {
        return true;
    }
    let words = words(name.rsplit_once('.').map_or(name, |(stem, _)| stem));
    let is_word = |word: &String| SECRET_WORDS.contains(&word.as_str());
    let whole = words.concat();
    let mut directories = directory.split('/').map(str::to_lowercase);
    words.iter().any(is_word)
        || directories.any(|name| is_word(&name))
        || SECRET_NAMES.contains(&whole.as_str())
        || ending == "json"
            && (whole.starts_with("serviceaccount")
                || whole.contains("firebaseadminsdk")
                || words.iter().any(|word| word == "key")
                    && words.iter().any(|word| KEY_OWNERS.contains(&word.as_str()))
                || whole == "auth"
                    && !directory
                        .split('/')
                        .any(|name| TEXT_DIRECTORIES.contains(&name.to_lowercase().as_str())))
}

/// Keys of a service with these words in their name, such as `gcp-key.json`.
const KEY_OWNERS: &[&str] = &[
    "account", "deploy", "gcp", "gke", "google", "private", "sa", "service", "signing",
];
/// An `auth.json` in one of these directories holds the texts of a sign-in page.
const TEXT_DIRECTORIES: &[&str] = &[
    "i18n",
    "l10n",
    "lang",
    "langs",
    "languages",
    "locale",
    "locales",
    "translations",
];

/// The starts of access tokens, and how many characters follow at least.
const TOKENS: &[(&str, usize)] = &[
    ("ghp_", 36),
    ("gho_", 36),
    ("ghs_", 36),
    ("ghu_", 36),
    ("github_pat_", 60),
    ("glpat-", 20),
    ("sk-ant-", 40),
    ("sk-proj-", 40),
    ("xoxb-", 40),
    ("xoxp-", 40),
];

/// Whether the text of a file shows that it holds secrets, whatever its name is:
/// a private key, an access token of a known form, or the cookies of a browser
/// that has signed in. A password of no known form is not found.
pub fn holds_secret(text: &str) -> bool {
    has_private_key(text) || has_token(text) || is_browser_state(text)
}

/// The text from `at` with at most `length` bytes.
fn part(text: &str, at: usize, length: usize) -> &str {
    let mut end = text.len().min(at + length);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[at..end]
}

/// A PEM header with a key after it. Code that only looks for the header has none.
fn has_private_key(text: &str) -> bool {
    text.match_indices("PRIVATE KEY").any(|(at, found)| {
        let mut from = at.saturating_sub(40);
        while !text.is_char_boundary(from) {
            from += 1;
        }
        let header = text[from..at]
            .rsplit_once("-----BEGIN ")
            .is_some_and(|(_, kind)| kind.chars().all(|c| c.is_ascii_uppercase() || c == ' '));
        let rest = &text[at + found.len()..];
        let rest = rest.strip_prefix(" BLOCK").unwrap_or(rest);
        header
            && rest.starts_with("-----")
            && part(rest, 0, 600)
                .split(|c: char| !(c.is_ascii_alphanumeric() || "+/=".contains(c)))
                .any(|line| {
                    line.len() >= 40
                        && line.contains(|c: char| c.is_ascii_digit())
                        && line.contains(|c: char| c.is_ascii_uppercase())
                        && line.contains(|c: char| c.is_ascii_lowercase())
                })
    })
}

/// Not a placeholder such as `xxxxxxxx` or the key of an example.
fn is_random(token: &str, different: usize) -> bool {
    let mut characters: Vec<char> = token.chars().collect();
    characters.sort_unstable();
    characters.dedup();
    characters.len() >= different && !token.contains("EXAMPLE")
}

/// What follows `start` where it is not the middle of a word, up to the first
/// character that no token has.
fn tokens<'a>(
    text: &'a str,
    start: &'static str,
    takes: fn(char) -> bool,
) -> impl Iterator<Item = &'a str> {
    text.match_indices(start)
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_ascii_alphanumeric()))
        .map(move |(at, _)| {
            let rest = &text[at + start.len()..];
            &rest[..rest.find(|c| !takes(c)).unwrap_or(rest.len())]
        })
}

fn has_token(text: &str) -> bool {
    let known = TOKENS.iter().any(|(start, length)| {
        let takes = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        tokens(text, start, takes).any(|token| token.len() >= *length && is_random(token, 10))
    });
    // The id of an access key of AWS. Its secret is next to it.
    known
        || ["AKIA", "ASIA"].into_iter().any(|start| {
            let takes = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
            tokens(text, start, takes).any(|token| token.len() == 16 && is_random(token, 8))
        })
}

/// The stored state of a browser, as Playwright saves it after a sign-in.
fn is_browser_state(text: &str) -> bool {
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if !(text.starts_with('{') && text.contains("\"cookies\"") && text.contains("\"origins\"")) {
        return false;
    }
    let Ok(state) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let has = |list: &str, field: &str| {
        let mut items = state[list].as_array().into_iter().flatten();
        items.any(|item| match &item[field] {
            Value::String(value) => !value.is_empty(),
            Value::Array(values) => !values.is_empty(),
            _ => false,
        })
    };
    has("cookies", "value") || has("origins", "localStorage")
}

/// The words of a name in lower case: `clientSecret-1` has three.
fn words(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut was_lower = false;
    for character in name.chars() {
        if !character.is_alphanumeric() || was_lower && character.is_uppercase() {
            words.push(String::new());
        }
        was_lower = character.is_lowercase();
        if character.is_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.extend(character.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::Directory;
    use serde_json::json;

    fn ignores(rules: &str, path: &str) -> bool {
        let rules = Rules::parse(rules);
        let (path, is_directory) = match path.strip_suffix('/') {
            Some(path) => (path, true),
            None => (path, false),
        };
        let path: Vec<char> = path.chars().collect();
        rules.decide(&path, is_directory).unwrap_or(false)
    }

    #[test]
    fn patterns_mean_what_they_mean_for_git() {
        for (pattern, ignored, kept) in [
            (
                "a.json",
                &["a.json", "x/y/a.json", "a.json/"][..],
                &["aa.json", "a.jsonc"][..],
            ),
            ("/a.json", &["a.json"], &["x/a.json"]),
            ("x/a.json", &["x/a.json"], &["y/x/a.json"]),
            ("build/", &["build/", "x/build/"], &["build"]),
            ("*.yml", &["a.yml", ".yml", "x/b.yml"], &["a.yaml"]),
            ("x/*.yml", &["x/a.yml"], &["x/y/a.yml"]),
            ("a*b*c", &["abc", "aXbYbc"], &["abcd"]),
            ("a?c", &["abc", "aяc"], &["ac"]),
            ("**/a", &["a", "x/a", "x/y/a"], &["xa", "a/x"]),
            ("x/**", &["x/a", "x/y/a"], &["x/", "yx/a"]),
            ("x/**/a", &["x/a", "x/y/a", "x/y/z/a"], &["xa", "x/ya"]),
            (
                "**/x/*/a*.ts",
                &["x/y/a.ts", "x/x/y/ab.ts"],
                &["x/a.ts", "x/y/z/a.ts"],
            ),
            ("x**y", &["xy", "xay"], &["x/y"]),
            ("**", &["a", "x/a"], &[]),
            ("[ab]", &["a", "b"], &["c", "ab"]),
            ("[!a-c]", &["d"], &["a", "b"]),
            ("[]-]", &["]", "-"], &["a"]),
            ("[[:digit:]x]", &["1", "x"], &["a", ":"]),
            ("[a", &[], &["a", "[a"]),
            ("[a[:x:]]", &[], &["a", "x"]),
            ("**\\/a", &["x/a", "x/y/a"], &["a"]),
            ("a\\*", &["a*"], &["ab"]),
            ("a\\", &[], &["a", "a\\"]),
            ("\\#a\n\\!b", &["#a", "!b"], &["a"]),
            ("a  \nb\\ ", &["a", "b "], &["a  ", "b"]),
            ("# a\n\n/\n", &[], &["a", "# a"]),
            ("\u{feff}a\r\nb\r", &["a", "b"], &["a\r"]),
            ("*.log\n!keep.log", &["a.log"], &["keep.log"]),
            ("!a\na", &["a"], &[]),
        ] {
            for path in ignored {
                assert!(ignores(pattern, path), "{pattern:?} {path:?}");
            }
            for path in kept {
                assert!(!ignores(pattern, path), "{pattern:?} {path:?}");
            }
        }
    }

    /// The time grows with the length, not with the number of stars.
    #[test]
    fn a_pattern_with_many_stars_ends() {
        let pattern = format!("{}b", "a*".repeat(200));
        assert!(!ignores(&pattern, &"a".repeat(4000)));
        let pattern = format!("{}b", "**/a*/".repeat(200));
        assert!(!ignores(&pattern, &"a/".repeat(2000)));
    }

    #[test]
    fn the_rules_above_a_part_of_a_working_copy_count() {
        let copy = Directory::new();
        copy.write(".git/info/exclude", "local.ts\n");
        copy.write(".gitignore", "/web/out/\n*.secret.ts\n/web/src/a.ts\n");
        copy.write("web/.gitignore", "!kept.secret.ts\n/src/b.ts\n");
        copy.write("../.gitignore", "*\n");
        copy.write("web/src/a.ts", "");
        let root = copy.path().join("web/src");
        let ignored = Ignored::above(&root, |_| false).unwrap();
        for (path, expected) in [
            ("local.ts", true),
            ("x.secret.ts", true),
            ("kept.secret.ts", false),
            ("a.ts", true),
            ("b.ts", true),
            ("c.ts", false),
        ] {
            assert_eq!(ignored.ignores(path, false), expected, "{path}");
        }

        // Without `.git`, only what may be read counts.
        std::fs::remove_dir_all(copy.path().join(".git")).unwrap();
        let ignored = Ignored::above(&root, |path| path.starts_with(copy.path())).unwrap();
        assert!(ignored.ignores("x.secret.ts", false) && !ignored.ignores("c.ts", false));
        let ignored = Ignored::above(&root, |path| path.starts_with(&root)).unwrap();
        assert!(!ignored.ignores("x.secret.ts", false));

        copy.write("web/src/.gitignore", vec![b'a'; MAX_RULES as usize + 1]);
        assert!(ignored.enter(&root, "").is_err());
    }

    /// In a linked worktree and in a submodule `.git` is a file.
    #[test]
    fn the_rules_of_git_are_found_through_a_git_file() {
        let base = Directory::new();
        base.write("main/.git/info/exclude", "shared.ts\n");
        base.write("main/.git/worktrees/w/commondir", "../..\n");
        base.write("w/.git", "gitdir: ../main/.git/worktrees/w\n");
        base.write("main/.git/modules/sub/info/exclude", "module.ts\n");
        base.write("main/sub/.git", "gitdir: ../.git/modules/sub\n");
        base.write("alone/.git", "gitdir: /nowhere/.git/worktrees/alone\n");
        base.write("odd/.git", "not a link\n");
        for (top, hidden) in [
            ("w", Some("shared.ts")),
            ("main/sub", Some("module.ts")),
            ("alone", None),
            ("odd", None),
        ] {
            base.write(&format!("{top}/.gitignore"), "own.ts\n");
            let root = base.path().join(top);
            let above = Ignored::above(&root, |_| false).unwrap_or_else(|error| panic!("{error}"));
            let ignored = above.enter(&root, "").unwrap().unwrap();
            assert!(ignored.ignores("own.ts", false), "{top}");
            assert!(!ignored.ignores("a.ts", false), "{top}");
            if let Some(hidden) = hidden {
                assert!(ignored.ignores(hidden, false), "{top}");
            }
        }
    }

    #[test]
    fn a_text_tells_that_a_file_holds_secrets() {
        // Made up, and in pieces so that this file holds none.
        let line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let key = |kind: &str, body: &str| format!("-----BEGIN {kind}-----\n{body}\n");
        let pem = key("PRIVATE KEY", line);
        let token = |start: &str| format!("{start}a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8s9T0");
        for text in [
            pem.clone(),
            key("RSA PRIVATE KEY", line),
            key("OPENSSH PRIVATE KEY", line),
            key("PGP PRIVATE KEY BLOCK", &format!("Version: 1\n\n{line}")),
            json!({"type": "service_account", "private_key": pem}).to_string(),
            format!("const key = `{pem}`;"),
            token("token = \"ghp_"),
            token("key: sk-ant-api03-"),
            format!("aws_access_key_id = AKIA{}", "Q7RTZ2MXB9KD4WVN"),
            json!({"cookies": [{"name": "s", "value": "v"}], "origins": []}).to_string(),
            json!({"cookies": [], "origins": [{"origin": "o", "localStorage": [{}]}]}).to_string(),
        ] {
            assert!(holds_secret(&text), "{text}");
        }
        // Split, so that the secret scan of the repository does not take these.
        for text in [
            concat!("if (pem.startsWith('-----BEGIN ", "PRIVATE KEY-----')) {}").to_owned(),
            key("PRIVATE KEY", "..."),
            key("PUBLIC KEY", line),
            key("CERTIFICATE", line),
            format!("ghp_{}", "x".repeat(36)),
            token("highp_"),
            "AKIAIOSFODNN7EXAMPLE".to_owned(),
            json!({"cookies": [], "origins": []}).to_string(),
            json!({"cors": {"cookies": true, "origins": ["a"]}}).to_string(),
            json!({"password": "Password", "token": "Token"}).to_string(),
        ] {
            assert!(!holds_secret(&text), "{text}");
        }
    }

    #[test]
    fn a_name_tells_that_a_file_holds_secrets() {
        for path in [
            ".env.yml",
            ".env.production.json",
            ".env-local.json",
            "production.env.json",
            "secrets.json",
            "Secrets.YAML",
            "client_secret_1.apps.json",
            "clientSecret.json",
            "app-credentials.yml",
            "passwords.txt",
            "api-keys.json",
            "local.settings.json",
            "serviceAccountKey.json",
            "shop-firebase-adminsdk-x1.json",
            "production.auto.tfvars.json",
            "deploy/secrets/db.yaml",
            "server.pem",
            "playwright/storageState.json",
            "auth.json",
            "e2e/Auth.json",
            "deploy/gcp-key.json",
            "sa-key.json",
            "deployKey.json",
        ] {
            let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
            assert!(is_secret(directory, name), "{path}");
        }
        for path in [
            "src/secrets.ts",
            "src/secrets/load.ts",
            "docs/secrets.md",
            ".environment.json",
            ".eslintrc.json",
            "environment.json",
            "secretary.json",
            "password-reset.json",
            "tokens.json",
            "charts/service-account.yaml",
            "keyboard.json",
            "primary-key.json",
            "hot-keys.json",
            "src/locales/en/auth.json",
            "i18n/auth.json",
            "auth.config.json",
            "src/auth.ts",
        ] {
            let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
            assert!(!is_secret(directory, name), "{path}");
        }
        assert!(is_secret_directory(".ssh") && !is_secret_directory("secrets"));
    }
}
