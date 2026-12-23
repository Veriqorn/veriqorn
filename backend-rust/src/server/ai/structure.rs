//! The parts of a project, as its source files show them. The knowledge base
//! takes its topics from these, and the coverage its units.

use super::catalog::SourceFile;
use std::collections::{BTreeMap, HashMap};

/// A part of a project: the files below a directory of one name, or with a name
/// about one thing.
pub struct Area {
    /// Lower case words in the singular, such as `user profile`.
    pub key: String,
    /// The same as a title.
    pub name: String,
    /// Indexes into the files that were given, in the order of their paths.
    pub files: Vec<usize>,
}

/// Extensions of files with code. Documents and configuration name no parts.
const CODE: &[&str] = &[
    "c", "cc", "cjs", "cpp", "cs", "dart", "ex", "exs", "go", "java", "js", "jsx", "kt", "mjs",
    "php", "py", "rb", "rs", "scala", "svelte", "swift", "ts", "tsx", "vue",
];

/// Directories that say how code is organized, not what it is about.
const LAYOUT: &[&str] = &[
    "api",
    "app",
    "apps",
    "backend",
    "client",
    "cmd",
    "com",
    "common",
    "components",
    "controllers",
    "core",
    "dist",
    "domain",
    "domains",
    "entities",
    "features",
    "frontend",
    "handlers",
    "helpers",
    "hooks",
    "internal",
    "io",
    "java",
    "kotlin",
    "lib",
    "libs",
    "main",
    "models",
    "modules",
    "net",
    "org",
    "packages",
    "pages",
    "pkg",
    "python",
    "repositories",
    "resources",
    "routes",
    "scala",
    "screens",
    "server",
    "services",
    "shared",
    "source",
    "sources",
    "src",
    "types",
    "utils",
    "views",
    "web",
];

/// Words of a file name that say what kind of file it is.
const ROLES: &[&str] = &[
    "component",
    "components",
    "controller",
    "controllers",
    "d",
    "dto",
    "dtos",
    "entities",
    "entity",
    "handler",
    "handlers",
    "impl",
    "index",
    "init",
    "main",
    "mod",
    "model",
    "models",
    "module",
    "page",
    "pages",
    "repository",
    "route",
    "routes",
    "screen",
    "service",
    "services",
    "spec",
    "test",
    "tests",
    "type",
    "types",
    "utils",
    "view",
    "views",
];

/// Short words that are written in capitals.
const ACRONYMS: &[&str] = &[
    "ai", "api", "ci", "cli", "db", "kb", "llm", "mcp", "rag", "sdk", "sso", "ui", "url",
];

fn extension(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, extension)| extension)
}

pub fn is_code(path: &str) -> bool {
    CODE.contains(&extension(path).to_ascii_lowercase().as_str())
}

pub fn is_test_file(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    let (directories, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let in_test_directory = directories
        .split('/')
        .any(|part| matches!(part, "__tests__" | "test" | "tests" | "e2e"));
    let mut words = name.split(['-', '_', '.']);
    in_test_directory || words.any(|word| matches!(word, "test" | "spec"))
}

/// The words of a name: `userProfile.service` has `user`, `profile` and
/// `service`.
pub fn words(text: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut lower = false;
    for character in text.chars() {
        if !character.is_alphanumeric() || (lower && character.is_uppercase()) {
            words.push(String::new());
        }
        lower = character.is_lowercase();
        if character.is_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.extend(character.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

pub fn singular(word: &str) -> String {
    if word.len() > 4
        && let Some(stem) = word.strip_suffix("ies")
    {
        return format!("{stem}y");
    }
    let plural = word.len() > 3 && word.ends_with('s');
    if !plural || ["ss", "us", "is"].iter().any(|end| word.ends_with(end)) {
        word.to_owned()
    } else {
        word[..word.len() - 1].to_owned()
    }
}

/// `ai analysis` as `AI analysis`.
pub fn title(words: &str) -> String {
    let words = words.split(' ').enumerate().map(|(index, word)| {
        if ACRONYMS.contains(&word) {
            return word.to_uppercase();
        }
        let mut letters = word.chars();
        match letters.next() {
            Some(first) if index == 0 => first.to_uppercase().chain(letters).collect(),
            _ => word.to_owned(),
        }
    });
    words.collect::<Vec<_>>().join(" ")
}

/// What a file is about: the first directory that is not only layout, else the
/// words of its own name. `skipped` directories are the ones that all files of
/// its repository are in.
fn subject(path: &str, skipped: usize) -> Option<Vec<String>> {
    let mut parts: Vec<&str> = path.split('/').skip(skipped).collect();
    let file = parts.pop()?;
    let meaningful = parts.iter().find(|part| {
        let part = part.to_ascii_lowercase();
        !part.is_empty()
            && !part.starts_with(['.', '[', '(', '$', '_'])
            && !LAYOUT.contains(&&*part)
    });
    let name = match meaningful {
        Some(directory) => words(directory),
        None => {
            let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
            let mut name = words(stem);
            name.retain(|word| !ROLES.contains(&word.as_str()));
            name
        }
    };
    (!name.is_empty()).then_some(name)
}

/// How many leading directories the code files of each repository share.
fn shared_depth(files: &[SourceFile]) -> HashMap<&str, usize> {
    let mut shared: HashMap<&str, Vec<&str>> = HashMap::new();
    for file in files {
        if !is_code(&file.path) || is_test_file(&file.path) {
            continue;
        }
        let mut directories: Vec<&str> = file.path.split('/').collect();
        directories.pop();
        shared
            .entry(&file.repository)
            .and_modify(|common| {
                let same = common.iter().zip(&directories).take_while(|(a, b)| a == b);
                let length = same.count();
                common.truncate(length);
            })
            .or_insert(directories);
    }
    let depths = shared.into_iter();
    depths
        .map(|(repository, common)| (repository, common.len()))
        .collect()
}

/// The parts of a project, the largest first. Test files belong to none.
pub fn areas(files: &[SourceFile]) -> Vec<Area> {
    let depth = shared_depth(files);
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_cached_key(|&index| {
        let file = &files[index];
        (
            file.path.to_lowercase(),
            file.path.clone(),
            file.repository.clone(),
        )
    });
    let mut found: BTreeMap<String, (String, Vec<usize>)> = BTreeMap::new();
    for index in order {
        let file = &files[index];
        if !is_code(&file.path) || is_test_file(&file.path) {
            continue;
        }
        let skipped = depth.get(file.repository.as_str()).copied().unwrap_or(0);
        let Some(mut name) = subject(&file.path, skipped) else {
            continue;
        };
        let plain = name.join(" ");
        if let Some(last) = name.last_mut() {
            *last = singular(last);
        }
        let (shown, files) = found.entry(name.join(" ")).or_default();
        // The longer form is the plural, which reads better as a title.
        if plain.len() > shown.len() {
            *shown = plain;
        }
        files.push(index);
    }
    let mut areas: Vec<Area> = found
        .into_iter()
        .map(|(key, (shown, files))| Area {
            key,
            name: title(&shown),
            files,
        })
        .collect();
    areas.sort_by(|a, b| b.files.len().cmp(&a.files.len()).then(a.key.cmp(&b.key)));
    areas
}

#[cfg(test)]
pub(crate) fn file(path: &str, content: &str) -> SourceFile {
    SourceFile {
        repository: "app".into(),
        path: path.into(),
        content: content.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(paths: &[&str]) -> Vec<(String, usize)> {
        let files: Vec<_> = paths.iter().map(|path| file(path, "")).collect();
        let areas = areas(&files).into_iter();
        areas.map(|area| (area.name, area.files.len())).collect()
    }

    #[test]
    fn parts_are_named_after_directories_and_files() {
        let found = named(&[
            "src/orders/create.ts",
            "src/order.service.ts",
            "src/routes/paymentMethods.ts",
            "src/index.ts",
            "src/orders/create.spec.ts",
            "docs/shipping.md",
        ]);
        assert_eq!(
            found,
            [("Orders".to_owned(), 2), ("Payment methods".to_owned(), 1)]
        );
    }

    #[test]
    fn directories_that_every_file_is_in_name_nothing() {
        let found = named(&[
            "src/main/java/com/acme/shop/order/OrderService.java",
            "src/main/java/com/acme/shop/cart/CartController.java",
        ]);
        assert_eq!(found, [("Cart".to_owned(), 1), ("Order".to_owned(), 1)]);
    }
}
