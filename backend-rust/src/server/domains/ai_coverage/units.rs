//! The units whose coverage is measured, and how tests are matched to them: by
//! words in the names of imported results, and by the sources of indexed tests.

use crate::server::ai::catalog::SourceFile;
use std::collections::{BTreeMap, HashSet};

pub(super) struct Unit {
    /// `METHOD:/path` for a route of the server, else a name.
    pub id: &'static str,
    pub kind: &'static str,
    pub module: &'static str,
    pub name: &'static str,
    pub critical: bool,
    /// Lower case. A result belongs to the unit when its name has one of them.
    pub keywords: &'static [&'static str],
}

const fn unit(
    id: &'static str,
    kind: &'static str,
    module: &'static str,
    name: &'static str,
    critical: bool,
    keywords: &'static [&'static str],
) -> Unit {
    Unit {
        id,
        kind,
        module,
        name,
        critical,
        keywords,
    }
}

const API: &str = "api_endpoint";
const UI: &str = "ui_flow";
const OPERATION: &str = "domain_operation";

#[rustfmt::skip]
pub(super) const UNITS: &[Unit] = &[
    unit("POST:/api/v1/projects/:projectId/imports/allure-jobs", API, "imports", "Import Allure results", true, &["import", "allure", "upload", "zip"]),
    unit("GET:/api/v1/projects/:projectId/runs", API, "test-execution", "List test runs", true, &["test run", "runs list"]),
    unit("GET:/api/v1/projects/:projectId/runs/:runId", API, "test-execution", "Get test run details", true, &["run detail", "run/:id"]),
    unit("GET:/api/v1/projects/:projectId/runs/:runId/results", API, "test-results", "Get test results for a run", true, &["test result", "results"]),
    unit("POST:/api/v1/auth/session", API, "auth", "Create authenticated session", true, &["login", "auth", "session"]),
    unit("DELETE:/api/v1/auth/session", API, "auth", "End authenticated session", false, &["logout", "session"]),
    unit("GET:/api/v1/projects/:projectId/dashboard-metrics", API, "dashboard", "Dashboard metrics", true, &["dashboard metrics"]),
    unit("GET:/api/v1/projects", API, "projects", "List projects", true, &["project", "projects list"]),
    unit("POST:/api/v1/projects", API, "projects", "Create project", true, &["create project"]),
    unit("GET:/api/v1/settings/:key", API, "settings", "Get setting", false, &[]),
    unit("PUT:/api/v1/settings/:key", API, "settings", "Set setting", false, &[]),
    unit("POST:/api/v1/ai/failure-analyses", API, "ai-analysis", "AI failure analysis", false, &["ai analysis", "failure analysis", "failure-analys"]),
    unit("POST:/api/v1/projects/:projectId/runs/:runId/rerun", API, "test-rerun", "Create rerun job", true, &["rerun"]),
    unit("launches.list-view", UI, "launches", "Launches list view with filters", true, &["launch", "launches"]),
    unit("launches.open-details", UI, "launches", "Launch detail page with tests/defects", true, &["launch detail", "run detail"]),
    unit("launches.test-result-details", UI, "launches", "Test result detail (steps/attachments/trace)", true, &["test detail", "step", "attachment"]),
    unit("dashboard.overview", UI, "dashboard", "Dashboard overview with widgets", true, &["dashboard"]),
    unit("settings.project-management", UI, "settings", "Project management in settings", false, &["settings", "project"]),
    unit("settings.notifications", UI, "settings", "Notification configuration", false, &["notification", "settings"]),
    unit("import.manual-upload", UI, "import", "Manual upload flow", true, &["upload", "import"]),
    unit("notifications.dispatch-on-run-complete", OPERATION, "notifications", "Dispatch notifications on run completion", true, &["notification", "dispatch"]),
    unit("allure.run-lifecycle", OPERATION, "allure-import", "Allure run lifecycle (queued→processing→completed/failed)", true, &["imports allure results from a directory", "marks newly created import runs"]),
    unit("auth.jwt-cookie-flow", OPERATION, "auth", "JWT HttpOnly cookie authentication flow", true, &["jwt", "cookie", "auth"]),
    unit("projects.access-control", OPERATION, "projects", "Project-level access control enforcement", true, &["access", "permission", "guard"]),
];

/// The test files of an index, and the units that their sources touch.
pub(super) struct Indexed {
    pub files: u64,
    pub units: Vec<String>,
}

pub(super) fn indexed_tests(files: &[SourceFile]) -> Indexed {
    let mut sources = BTreeMap::new();
    for file in files.iter().filter(|file| is_test_file(&file.path)) {
        sources.insert((&file.repository, &file.path), &file.content);
    }
    let mut found = HashSet::new();
    for content in sources.values() {
        let source = without_imports(content);
        let new = UNITS
            .iter()
            .filter(|unit| !found.contains(unit.id) && mentions(&source, unit));
        let new: Vec<&str> = new.map(|unit| unit.id).collect();
        found.extend(new);
    }
    let mut units: Vec<String> = found.into_iter().map(str::to_owned).collect();
    units.sort_unstable();
    Indexed {
        files: sources.len() as u64,
        units,
    }
}

fn is_test_file(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    let (directories, name) = path.rsplit_once('/').unwrap_or(("", &path));
    let in_test_directory = directories
        .split('/')
        .any(|part| matches!(part, "test" | "tests" | "e2e"));
    let mut words = name.split(['-', '_', '.']);
    in_test_directory || words.any(|word| matches!(word, "test" | "spec"))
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
    use crate::server::route_list::{AI, CORE};

    #[test]
    fn units_name_real_routes_and_have_readable_names() {
        let listed: HashSet<String> = CORE
            .iter()
            .chain(AI)
            .map(|route| format!("{}:{}", route.method, route.path.trim_end_matches('/')))
            .collect();
        let mut ids = HashSet::new();
        for unit in UNITS {
            assert!(ids.insert(unit.id), "{}", unit.id);
            if unit.kind == API {
                let segments: Vec<String> = unit
                    .id
                    .split('/')
                    .map(|segment| match segment.strip_prefix(':') {
                        Some(name) => format!("{{{name}}}"),
                        None => segment.to_owned(),
                    })
                    .collect();
                let route = segments.join("/");
                assert!(listed.contains(&route), "{route}");
            }
            for keyword in unit.keywords {
                assert_eq!(*keyword, keyword.to_lowercase());
            }
            // Text that was decoded with the wrong code page starts like this.
            assert!(!unit.name.contains(['â', 'Ã']), "{}", unit.name);
        }
    }

    fn touched(path: &str, content: &str) -> Vec<String> {
        indexed_tests(&[SourceFile {
            repository: "app".into(),
            path: path.into(),
            content: content.into(),
        }])
        .units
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
        let runs = "GET:/api/v1/projects/:projectId/runs";
        let run = "GET:/api/v1/projects/:projectId/runs/:runId";
        let found = |content: &str| touched("a.spec.ts", content);
        let one = found("get(`/api/v1/projects/${encodeURIComponent(id)}/runs/7?page=1`)");
        assert!(
            one.contains(&run.into()) && !one.contains(&runs.into()),
            "{one:?}"
        );
        let all = found("request.get('/projects/42/runs/')");
        assert!(
            all.contains(&runs.into()) && !all.contains(&run.into()),
            "{all:?}"
        );
        // Another route below the same prefix, a longer word and a local path.
        for content in [
            "get('/api/v1/projects/1/dashboards')",
            "get('/api/v1/projects/1/runsheet')",
            "open('docs/projects/1/runs')",
        ] {
            let units = found(content);
            assert!(
                units.iter().all(|unit| !unit.contains("/runs")),
                "{content}: {units:?}"
            );
        }
    }

    #[test]
    fn imports_and_parts_of_words_are_no_evidence() {
        let source = "import { a } from './upload'\n} from '../session'\n\
                      const x = require('dashboard')\nprojectId; accessibility; sessionStorage";
        assert_eq!(touched("a.test.ts", source), Vec::<String>::new());
        let units = touched("a.test.ts", "it('shows the dashboard after uploads')");
        assert_eq!(
            units,
            [
                "POST:/api/v1/projects/:projectId/imports/allure-jobs",
                "dashboard.overview",
                "import.manual-upload"
            ]
        );
    }
}
