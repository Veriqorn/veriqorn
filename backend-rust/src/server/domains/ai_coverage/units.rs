//! The units whose coverage is measured, taken from the indexed sources of the
//! project: the routes that its server declares, its pages, and the parts that
//! have neither. Tests are matched to them by words in the names of imported
//! results, and by the sources of indexed tests.

use crate::server::ai::{
    catalog::SourceFile,
    structure::{self, is_code, is_test_file, singular, title, words},
};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// More would not be read by anybody, and the inventory has a size limit.
const MAX_ROUTES: usize = 300;
const MAX_PAGES: usize = 100;
const MAX_PARTS: usize = 40;

pub(super) struct Unit {
    /// `METHOD:/path` for a route of the server, else `ui:` or `part:` and a
    /// name.
    pub id: String,
    pub kind: &'static str,
    pub module: String,
    pub name: String,
    pub critical: bool,
    /// Lower case. A result belongs to the unit when its name has one of them.
    pub keywords: Vec<String>,
}

const API: &str = "api_endpoint";
const UI: &str = "ui_flow";
const OPERATION: &str = "domain_operation";

/// A route of the server with a path of this kind is critical, also to read.
const SENSITIVE: &[&str] = &[
    "auth", "login", "password", "payment", "checkout", "session", "token",
];

/// Objects that call a server rather than declare its routes.
const CLIENTS: &[&str] = &[
    "agent", "api", "axios", "browser", "cache", "client", "cy", "fetch", "form", "headers",
    "http", "map", "page", "params", "query", "request", "storage", "url",
];

const METHODS: &[&str] = &["get", "post", "put", "patch", "delete"];

/// The text in quotes at the start of `text`, and what follows it.
fn quoted(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let quote = text
        .chars()
        .next()
        .filter(|quote| "\"'`".contains(*quote))?;
    let text = &text[1..];
    let end = text.find([quote, '\n'])?;
    text[end..]
        .starts_with(quote)
        .then(|| (&text[..end], &text[end + 1..]))
}

/// The path of a route with its prefix, and parameters as `:name`.
fn route_path(prefix: &str, path: &str) -> Option<String> {
    if path.contains(char::is_whitespace) || path.contains("${") || path.contains("://") {
        return None;
    }
    let mut segments = Vec::new();
    for segment in prefix.split('/').chain(path.split('/')) {
        if segment.is_empty() {
            continue;
        }
        let parameter = [('{', '}'), ('<', '>'), ('[', ']')]
            .iter()
            .find_map(|(open, close)| segment.strip_prefix(*open)?.strip_suffix(*close));
        segments.push(match parameter {
            // `{id:int}` and `<int:id>` name `id`.
            Some(name) if segment.starts_with('<') => {
                format!(":{}", name.rsplit(':').next().unwrap_or(name))
            }
            Some(name) => format!(":{}", name.split(':').next().unwrap_or(name)),
            None => segment.to_owned(),
        });
    }
    (!segments.is_empty()).then(|| format!("/{}", segments.join("/")))
}

/// The word before the dot of a method call, empty at the start of a line.
fn receiver(before: &str) -> &str {
    let start = before
        .rfind(|character: char| !(character.is_alphanumeric() || character == '_'))
        .map_or(0, |index| index + 1);
    &before[start..]
}

/// The path that the decorator of a class puts in front of its routes.
fn class_prefix(source: &str) -> &str {
    let marks = [
        "@Controller(",
        "@RequestMapping(",
        "APIRouter(prefix=",
        "Elysia({ prefix: ",
        "[Route(",
    ];
    let found = marks.iter().find_map(|mark| {
        let start = source.find(mark)? + mark.len();
        quoted(&source[start..]).map(|(path, _)| path)
    });
    found.unwrap_or_default()
}

/// The routes that a source file declares, as method and path. This reads the
/// usual forms of the usual frameworks; it does not understand the language.
fn routes(source: &str) -> BTreeSet<(&'static str, String)> {
    let mut found = BTreeSet::new();
    let prefix = class_prefix(source);
    let mut add = |method: &'static str, path: &str| {
        if let Some(path) = route_path(prefix, path) {
            found.insert((method, path));
        }
    };
    for method in METHODS {
        let upper = method.to_ascii_uppercase();
        let name = title(method);
        // `app.get("/path", handler)` and `r.GET("/path", handler)`, and the
        // decorator `@router.get("/path")`.
        for call in [format!(".{method}("), format!(".{upper}(")] {
            for (start, _) in source.match_indices(&call) {
                let before = &source[..start];
                let owner = receiver(before);
                let line = before.rsplit('\n').next().unwrap_or_default().trim_start();
                let decorator = line.starts_with('@');
                let client = owner.to_ascii_lowercase();
                if !decorator && CLIENTS.iter().any(|word| client.ends_with(word)) {
                    continue;
                }
                let Some((path, rest)) = quoted(&source[start + call.len()..]) else {
                    continue;
                };
                // Without a handler it reads something, such as a map.
                if path.starts_with('/') && (decorator || rest.trim_start().starts_with(',')) {
                    add(method_name(method), path);
                }
            }
        }
        // `@Get("path")`, `@GetMapping("/path")`, `[HttpGet("path")]` and
        // `MapGet("/path", …)`. The decorators may stand without a path.
        for mark in [
            format!("@{name}("),
            format!("@{name}Mapping("),
            format!("[Http{name}("),
            format!(".Map{name}("),
        ] {
            for (start, _) in source.match_indices(&mark) {
                let rest = &source[start + mark.len()..];
                let rest = rest.trim_start();
                let rest = rest.strip_prefix("value = ").unwrap_or(rest);
                let path = quoted(rest).map_or("", |(path, _)| path);
                add(method_name(method), path);
            }
        }
    }
    // `.route("/path", get(handler))`, `@app.route("/path", methods=["POST"])`
    // and `HandleFunc("GET /path", handler)`.
    for mark in [".route(", ".HandleFunc(", ".Handle("] {
        for (start, _) in source.match_indices(mark) {
            let Some((path, rest)) = quoted(&source[start + mark.len()..]) else {
                continue;
            };
            let (stated, path) = match path.split_once(' ') {
                Some((method, path)) => (Some(method.to_ascii_lowercase()), path),
                None => (None, path),
            };
            if !path.starts_with('/') {
                continue;
            }
            let call = &rest[..call_end(rest)];
            let methods: Vec<&str> = METHODS
                .iter()
                .copied()
                .filter(|method| {
                    let upper = method.to_ascii_uppercase();
                    stated.as_deref() == Some(*method)
                        || call.contains(&format!("{method}("))
                        || call.contains(&format!("\"{upper}\""))
                        || call.contains(&format!("'{upper}'"))
                })
                .collect();
            if methods.is_empty() {
                add("GET", path);
            }
            for method in methods {
                add(method_name(method), path);
            }
        }
    }
    found
}

fn method_name(method: &str) -> &'static str {
    match method {
        "post" => "POST",
        "put" => "PUT",
        "patch" => "PATCH",
        "delete" => "DELETE",
        _ => "GET",
    }
}

/// Where the call that is open at the start of `text` closes.
fn call_end(text: &str) -> usize {
    let mut depth = 0usize;
    for (index, character) in text.char_indices() {
        match character {
            '(' => depth += 1,
            ')' if depth == 0 => return index,
            ')' => depth -= 1,
            _ => {}
        }
    }
    text.len()
}

/// The unit of a route. Its keywords are what a test of it may be called.
fn route(method: &str, path: &str) -> Unit {
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let fixed = |segment: &&str| {
        let version = segment.strip_prefix('v').is_some_and(|number| {
            !number.is_empty() && number.chars().all(|digit| digit.is_ascii_digit())
        });
        !segment.starts_with(':') && *segment != "api" && !version
    };
    let named: Vec<&str> = segments.iter().copied().filter(fixed).collect();
    // Below `/projects/:id/runs` it is about runs, not about projects.
    let module = match named.as_slice() {
        [first, second, ..] if segments.iter().any(|segment| segment.starts_with(':')) => {
            let before_parameter = segments
                .iter()
                .position(|segment| segment == first)
                .and_then(|index| segments.get(index + 1))
                .is_some_and(|next| next.starts_with(':'));
            if before_parameter { second } else { first }
        }
        [first, ..] => first,
        [] => "root",
    };
    let resource = words(named.last().copied().unwrap_or("root")).join(" ");
    let one = singular(&resource);
    let one = one.as_str();
    let item = segments
        .last()
        .is_some_and(|segment| segment.starts_with(':'));
    let mut keywords = match method {
        "POST" => vec![format!("create {one}"), format!("add {one}")],
        "PUT" | "PATCH" => vec![format!("update {one}"), format!("edit {one}")],
        "DELETE" => vec![format!("delete {one}"), format!("remove {one}")],
        _ if item => vec![format!("get {one}"), format!("{one} detail")],
        _ => vec![format!("list {resource}"), format!("{resource} list")],
    };
    // `POST /login` and `POST /runs/:id/rerun` are named after what they do.
    // A short word, such as `test`, would be in too many names.
    if method == "POST" && one == resource && resource.len() >= 5 {
        keywords.push(resource.clone());
    }
    let lower = path.to_lowercase();
    Unit {
        id: format!("{method}:{path}"),
        kind: API,
        module: singular(&words(module).join("-")),
        name: format!("{method} {path}"),
        critical: method != "GET" || SENSITIVE.iter().any(|word| lower.contains(word)),
        keywords,
    }
}

/// The page that a file of a web interface shows, if it shows one.
fn page(file: &SourceFile) -> Option<Unit> {
    let (stem, extension) = file.path.rsplit_once('.')?;
    if !["tsx", "jsx", "vue", "svelte"].contains(&extension) {
        return None;
    }
    let mut parts: Vec<&str> = stem.split('/').collect();
    let mut name = parts.pop()?;
    let in_pages = parts
        .iter()
        .any(|part| ["pages", "routes", "screens", "views"].contains(part));
    let of_next = parts.contains(&"app") && name == "page";
    if !in_pages && !of_next && !name.to_ascii_lowercase().ends_with("page") {
        return None;
    }
    if ["index", "page", "+page"].contains(&name) {
        name = parts.pop()?;
    }
    let mut named = words(name);
    named.retain(|word| !["page", "screen", "view"].contains(&word.as_str()));
    // Frames and redirects are no page that a user visits.
    let frames = ["app", "document", "host", "layout", "redirects", "root"];
    if named
        .last()
        .is_none_or(|last| frames.contains(&last.as_str()))
    {
        return None;
    }
    let plain = named.join(" ");
    let joined = named.concat();
    Some(Unit {
        id: format!("ui:{}/{stem}", file.repository),
        kind: UI,
        module: named.join("-"),
        name: format!("{} page", title(&plain)),
        critical: SENSITIVE.iter().any(|word| joined.contains(word)),
        keywords: vec![format!("{plain} page"), plain],
    })
}

/// The units of a project: first its routes, then its pages, then the parts of
/// its code that declare neither, the largest first.
pub(super) fn units(files: &[SourceFile]) -> Vec<Unit> {
    let mut declared = BTreeSet::new();
    let mut pages = BTreeMap::new();
    let mut shown = HashSet::new();
    for (index, file) in files.iter().enumerate() {
        if !is_code(&file.path) || is_test_file(&file.path) {
            continue;
        }
        let found = routes(&file.content);
        if !found.is_empty() {
            shown.insert(index);
            declared.extend(found);
        }
        if let Some(unit) = page(file) {
            shown.insert(index);
            pages.entry(unit.id.clone()).or_insert(unit);
        }
    }
    let mut units: Vec<Unit> = declared
        .iter()
        .take(MAX_ROUTES)
        .map(|(method, path)| route(method, path))
        .collect();
    units.extend(pages.into_values().take(MAX_PAGES));
    // In a project with routes or pages, a single other file is a helper.
    let least = if units.is_empty() { 1 } else { 2 };
    let parts = structure::areas(files).into_iter().filter(|area| {
        area.files.len() >= least && !area.files.iter().any(|index| shown.contains(index))
    });
    units.extend(parts.take(MAX_PARTS).map(|area| Unit {
        id: format!("part:{}", area.key.replace(' ', "-")),
        kind: OPERATION,
        module: area.key.replace(' ', "-"),
        keywords: vec![area.name.to_lowercase()],
        name: area.name,
        critical: false,
    }));
    units
}

/// The test files of an index, and the units that their sources touch.
pub(super) struct Indexed {
    pub files: u64,
    pub units: Vec<String>,
}

pub(super) fn indexed_tests(files: &[SourceFile], units: &[Unit]) -> Indexed {
    let mut sources = BTreeMap::new();
    for file in files.iter().filter(|file| is_test_file(&file.path)) {
        sources.insert((&file.repository, &file.path), &file.content);
    }
    let mut found = HashSet::new();
    for content in sources.values() {
        let source = without_imports(content);
        let new = units
            .iter()
            .filter(|unit| !found.contains(unit.id.as_str()) && mentions(&source, unit));
        let new: Vec<&str> = new.map(|unit| unit.id.as_str()).collect();
        found.extend(new);
    }
    let mut units: Vec<String> = found.into_iter().map(str::to_owned).collect();
    units.sort_unstable();
    Indexed {
        files: sources.len() as u64,
        units,
    }
}

/// The lower case source without the lines that only load modules. Otherwise
/// every file with an `import` would test the import of results.
fn without_imports(source: &str) -> String {
    let loads = |line: &str| {
        let starts = ["import ", "import{", "from ", "} from ", "export * from "];
        starts.iter().any(|start| line.starts_with(start)) || line.contains("require(")
    };
    let lines = source.lines().filter(|line| !loads(line.trim_start()));
    lines.collect::<Vec<_>>().join("\n").to_lowercase()
}

fn mentions(source: &str, unit: &Unit) -> bool {
    let path = unit.id.split_once(':').map(|(_, path)| path);
    if unit.kind == API && path.is_some_and(|path| requests(source, path)) {
        return true;
    }
    let mut keywords = unit.keywords.iter().filter(|keyword| keyword.len() >= 5);
    keywords.any(|keyword| has_words(source, keyword))
}

/// Whether `words` stand in the text on their own, or with a plural `s`.
fn has_words(text: &str, words: &str) -> bool {
    text.match_indices(words).any(|(start, _)| {
        let before = text[..start].chars().next_back();
        let rest = &text[start + words.len()..];
        let rest = rest.strip_prefix('s').unwrap_or(rest);
        !before.is_some_and(char::is_alphanumeric)
            && !rest.starts_with(|next: char| next.is_alphanumeric())
    })
}

fn ends_text(next: char) -> bool {
    next.is_whitespace() || "'\"`?#),;".contains(next)
}

/// Whether the source has the path of a route: after `/api/v1`, or at the start
/// of a text. A parameter stands for one segment, also `${…}`.
fn requests(source: &str, path: &str) -> bool {
    let path = path.to_lowercase();
    let path = path.strip_prefix("/api/v1").unwrap_or(&path);
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    let Some(first) = segments.first() else {
        return false;
    };
    // A path that starts with a parameter would be in every text.
    if first.starts_with(':') {
        return false;
    }
    source
        .match_indices(&format!("/{first}"))
        .any(|(start, _)| {
            let before = &source[..start];
            (before.ends_with("/api/v1") || before.ends_with(['\'', '"', '`', '}']))
                && follows(&source[start..], &segments)
        })
}

fn follows(mut rest: &str, segments: &[&str]) -> bool {
    for segment in segments {
        let Some(after) = rest.strip_prefix('/') else {
            return false;
        };
        let length = if !segment.starts_with(':') {
            after.starts_with(segment).then_some(segment.len())
        } else if after.starts_with("${") {
            after.find('}').map(|end| end + 1)
        } else {
            let end = after.find(|next| next == '/' || ends_text(next));
            Some(end.unwrap_or(after.len())).filter(|length| *length > 0)
        };
        let Some(length) = length else { return false };
        rest = &after[length..];
    }
    let rest = rest.strip_prefix('/').map_or(Some(rest), |after| {
        (after.is_empty() || after.starts_with(ends_text)).then_some(after)
    });
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(ends_text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::structure::file;

    fn declared(source: &str) -> Vec<String> {
        let found = routes(source).into_iter();
        found
            .map(|(method, path)| format!("{method} {path}"))
            .collect()
    }

    #[test]
    fn routes_of_common_frameworks_are_read() {
        for (source, expected) in [
            (
                "app.get('/api/v1/runs/:id', show)\nrouter\n  .post(\"/login\", login)",
                &["GET /api/v1/runs/:id", "POST /login"][..],
            ),
            (
                "@Controller('cart')\nclass C {\n  @Get()\n  all() {}\n  @Delete(':id')\n  drop() {}\n}",
                &["DELETE /cart/:id", "GET /cart"],
            ),
            (
                "@RequestMapping(\"/orders\")\nclass O {\n  @PostMapping(value = \"/{id}/pay\")\n}",
                &["POST /orders/:id/pay"],
            ),
            (
                "@router.get('/users/{user_id}')\ndef read(): pass\n@app.route('/ping', methods=['POST'])",
                &["GET /users/:user_id", "POST /ping"],
            ),
            (
                "Router::new().route(\"/items/{id}\", get(show).delete(drop))\nmux.HandleFunc(\"GET /health\", ok)",
                &["DELETE /items/:id", "GET /health", "GET /items/:id"],
            ),
        ] {
            assert_eq!(declared(source), expected, "{source}");
        }
    }

    #[test]
    fn a_call_of_a_server_declares_no_route() {
        let source = "await api.get('/runs', options)\napiClient.post('/login', body)\n\
                      params.get('/x')\nconst a = map.get('/y')";
        assert_eq!(declared(source), Vec::<String>::new());
    }

    #[test]
    fn units_are_those_of_the_project() {
        let files = [
            file("src/shop.ts", "app.post('/api/v1/orders', create)"),
            file("src/routes/check-out.tsx", "export function CheckOut() {}"),
            file("src/mailer/send.ts", "export const send = 1"),
            file("src/mailer/retry.ts", "export const retry = 1"),
            file("src/helper.ts", "export const helper = 1"),
            file("src/shop.spec.ts", "app.post('/api/v1/ignored', create)"),
        ];
        let units = units(&files);
        let found: Vec<_> = units
            .iter()
            .map(|unit| (unit.id.as_str(), unit.name.as_str(), unit.module.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("POST:/api/v1/orders", "POST /api/v1/orders", "order"),
                ("ui:app/src/routes/check-out", "Check out page", "check-out"),
                ("part:mailer", "Mailer", "mailer"),
            ]
        );
        assert!(units[0].critical && units[1].critical && !units[2].critical);
    }

    fn touched(units: &[Unit], path: &str, content: &str) -> Vec<String> {
        indexed_tests(&[file(path, content)], units).units
    }

    #[test]
    fn only_test_files_count() {
        for path in [
            "test/a.ts",
            "src/e2e/login.py",
            "a.spec.tsx",
            "pay_test.go",
            "test_pay.py",
        ] {
            assert!(is_test_file(path), "{path}");
        }
        for path in [
            "src/latest.ts",
            "src/contest/a.ts",
            "testing.md",
            "src/a.ts",
        ] {
            assert!(!is_test_file(path), "{path}");
        }
    }

    #[test]
    fn a_route_is_matched_as_a_whole() {
        let units = [
            route("GET", "/api/v1/projects/:projectId/runs"),
            route("GET", "/api/v1/projects/:projectId/runs/:runId"),
        ];
        let found = |content: &str| touched(&units, "a.spec.ts", content);
        let one = found("get(`/api/v1/projects/${encodeURIComponent(id)}/runs/7?page=1`)");
        assert_eq!(one, [units[1].id.clone()]);
        let all = found("request.get('/projects/42/runs/')");
        assert_eq!(all, [units[0].id.clone()]);
        // Another route below the same prefix, a longer word and a local path.
        for content in [
            "get('/api/v1/projects/1/dashboards')",
            "get('/api/v1/projects/1/runsheet')",
            "open('docs/projects/1/runs')",
        ] {
            assert_eq!(found(content), Vec::<String>::new(), "{content}");
        }
    }

    #[test]
    fn imports_and_parts_of_words_are_no_evidence() {
        let units = [route("POST", "/session"), route("GET", "/dashboards")];
        let source = "import { a } from './session'\n} from '../session'\n\
                      const x = require('create session')\nsessionStorage";
        assert_eq!(touched(&units, "a.test.ts", source), Vec::<String>::new());
        let found = touched(&units, "a.test.ts", "it('opens a session')");
        assert_eq!(found, ["POST:/session"]);
    }
}
