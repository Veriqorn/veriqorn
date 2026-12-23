//! Writes the articles. The topics are the parts of the project; a configured
//! language model puts the parts together into topics and writes about them.

use super::jobs::{self, Claim};
use crate::server::{
    ai::{
        catalog::{Catalog, chunks},
        prefix, read_setting,
        structure::{self, Area, is_test_file, title, words},
    },
    error::HttpError,
    llm::{self, LlmConfig, Message},
    state::ServerState,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;

const PROMPT_SETTING: &str = "aiKbGenerationPrompt";
const TUNING_SETTING: &str = "aiKbGenerationTuning";
/// How many topic articles the model writes unless the tuning says otherwise.
const ARTICLE_LIMIT: u64 = 50;
/// The width of `kb_article.title`.
const MAX_TITLE: usize = 500;
/// How many topics there are at most, the overview not counted.
const MAX_TOPICS: usize = 12;
/// How many parts of the project the model is told about.
const MAX_PARTS: usize = 80;
/// The width of `kb_article.category`.
const MAX_CATEGORY: usize = 100;
const CATEGORY: &str = "Project areas";
const SYSTEM: &str = "You generate concise stakeholder-facing product knowledge-base articles from indexed engineering evidence. Do not include reasoning. Respond only as JSON.";

pub(super) struct Article {
    pub slug: String,
    pub title: String,
    category: String,
    content: String,
    order: usize,
    metadata: Value,
    /// What the model reads about the sources. Not stored.
    brief: Vec<String>,
}

impl Article {
    pub fn to_json(&self) -> Value {
        json!({
            "slug": self.slug,
            "title": self.title,
            "content": self.content,
            "category": self.category,
            "order": self.order,
            "metadata": self.metadata,
        })
    }
}

pub(super) struct Draft {
    pub articles: Vec<Article>,
    /// Why the model did not write some articles.
    pub warning: Option<String>,
}

/// A topic of the knowledge base: parts of the project that belong together.
struct Topic {
    slug: String,
    title: String,
    category: String,
    description: String,
    /// The names of the parts.
    parts: Vec<String>,
    /// Indexes into the files of the catalog.
    files: Vec<usize>,
}

/// A name for the address of an article that no other one has.
fn slug(title: &str, taken: &[Topic]) -> String {
    let plain: Vec<String> = words(title)
        .into_iter()
        .map(|word| word.chars().filter(char::is_ascii_alphanumeric).collect())
        .filter(|word: &String| !word.is_empty())
        .collect();
    let mut plain = prefix(&plain.join("-"), 200).to_owned();
    if plain.is_empty() {
        plain = "topic".into();
    }
    let used =
        |slug: &str| slug == "index-overview" || taken.iter().any(|topic| topic.slug == slug);
    let mut slug = plain.clone();
    let mut number = 1;
    while used(&slug) {
        number += 1;
        slug = format!("{plain}-{number}");
    }
    slug
}

/// The topics without a model: the largest parts, one each.
fn topics_of_areas(areas: &[Area], limit: usize) -> Vec<Topic> {
    let mut topics: Vec<Topic> = Vec::new();
    for area in areas.iter().take(limit) {
        let count = area.files.len();
        let noun = if count == 1 { "file" } else { "files" };
        topics.push(Topic {
            slug: slug(&area.name, &topics),
            title: area.name.clone(),
            category: CATEGORY.into(),
            description: format!(
                "The part of the project named {}: {count} source {noun}.",
                area.name
            ),
            parts: vec![area.name.clone()],
            files: area.files.clone(),
        });
    }
    topics
}

/// The name of a file without its directories and extension, as words.
fn file_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    title(&words(stem).join(" "))
}

/// Asks the model to put the parts of the project together into topics.
fn grouping_prompt(catalog: &Catalog, areas: &[Area], limit: usize) -> String {
    let mut lines = vec![
        format!("Below are the parts of a software project: the name of each, how many source files it has and some of their names. Put them into at most {limit} topics for a knowledge base about this product."),
        "A topic is something that its users or its team would look up, such as a feature or a way of working. Leave out parts that are only technical helpers.".into(),
        "Return strict JSON: {\"topics\": [{\"title\": string, \"category\": string, \"description\": one sentence, \"parts\": [names of parts, exactly as written below]}]}.".into(),
        String::new(),
        "Parts:".into(),
    ];
    for area in areas.iter().take(MAX_PARTS) {
        let names: Vec<String> = area
            .files
            .iter()
            .take(5)
            .map(|&index| file_name(&catalog.files[index].path))
            .collect();
        lines.push(format!(
            "- {} ({}): {}",
            area.name,
            area.files.len(),
            names.join(", ")
        ));
    }
    lines.join("\n")
}

/// The topics of a reply to [`grouping_prompt`]. Only parts that the project
/// has count, and a topic without one is dropped.
fn grouped(reply: &str, areas: &[Area], limit: usize) -> Vec<Topic> {
    let fenced = reply
        .split("```json")
        .skip(1)
        .filter_map(|part| part.split_once("```"))
        .map(|(body, _)| body);
    let listed = fenced.chain(objects(reply)).find_map(|candidate| {
        let value: Value = serde_json::from_str(candidate.trim()).ok()?;
        value["topics"].as_array().cloned()
    });
    let mut topics: Vec<Topic> = Vec::new();
    for entry in listed.unwrap_or_default() {
        let text = |name: &str, limit: usize| {
            let value = entry[name].as_str().unwrap_or_default().replace('\0', "");
            prefix(value.trim(), limit).to_owned()
        };
        let mut parts = Vec::new();
        let mut files = Vec::new();
        for name in entry["parts"].as_array().into_iter().flatten() {
            let Some(name) = name.as_str() else { continue };
            let found = areas
                .iter()
                .find(|area| area.name.eq_ignore_ascii_case(name.trim()));
            if let Some(area) = found
                && !parts.contains(&area.name)
            {
                parts.push(area.name.clone());
                files.extend_from_slice(&area.files);
            }
        }
        let title = text("title", MAX_TITLE);
        if title.is_empty() || files.is_empty() || topics.len() == limit {
            continue;
        }
        let category = text("category", MAX_CATEGORY);
        let description = text("description", 1000);
        topics.push(Topic {
            slug: slug(&title, &topics),
            category: if category.is_empty() {
                CATEGORY.into()
            } else {
                category
            },
            description: if description.is_empty() {
                format!("About {title}.")
            } else {
                description
            },
            title,
            parts,
            files,
        });
    }
    topics
}

/// The text of a source file that says something about behavior.
fn excerpt(content: &str) -> String {
    // Fenced blocks and imports are left out.
    let mut text = String::new();
    for (index, part) in content.split("```").enumerate() {
        if index % 2 == 0 {
            text.push_str(part);
            text.push(' ');
        }
    }
    let mut rest = text.as_str();
    let mut plain = String::new();
    while let Some(start) = rest.find("import") {
        let after = &rest[start + "import".len()..];
        match after.find(';') {
            Some(end) if after.starts_with(char::is_whitespace) => {
                plain.push_str(&rest[..start]);
                plain.push(' ');
                rest = &after[end + 1..];
            }
            _ => {
                plain.push_str(&rest[..start + "import".len()]);
                rest = after;
            }
        }
    }
    plain.push_str(rest);
    let plain = plain
        .replace("export ", "")
        .replace(['{', '}', '[', ']', '(', ')', ';'], " ");
    let normalized = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let declarations = [
        "const ",
        "let ",
        "var ",
        "function ",
        "class ",
        "type ",
        "interface ",
    ];
    let sentences: Vec<&str> = normalized
        .split_inclusive(['.', '!', '?'])
        .map(str::trim)
        .filter(|part| part.encode_utf16().count() >= 40)
        .filter(|part| {
            let start = part.to_lowercase();
            !declarations.iter().any(|word| start.starts_with(word))
        })
        .take(2)
        .collect();
    let selected = if sentences.is_empty() {
        normalized.clone()
    } else {
        sentences.join(" ")
    };
    prefix(&selected, 700).to_owned()
}

/// How many test files have the words of a part in their path.
fn tests_of(catalog: &Catalog, parts: &[String]) -> usize {
    let parts: Vec<Vec<String>> = parts.iter().map(|part| words(part)).collect();
    let about = |path: &str| {
        let found: Vec<String> = words(path)
            .iter()
            .map(|word| structure::singular(word))
            .collect();
        parts.iter().any(|part| {
            part.iter()
                .all(|word| found.contains(&structure::singular(word)))
        })
    };
    let tests = catalog.files.iter();
    tests
        .filter(|file| is_test_file(&file.path) && about(&file.path))
        .count()
}

/// The articles without a language model: they say no more than the sources
/// show.
fn fixed(catalog: &Catalog, topics: &[Topic]) -> Vec<Article> {
    let mut overview = vec![
        "# Documentation Overview".to_owned(),
        String::new(),
        "This knowledge base describes the project by its parts, as its indexed sources show them. Generate it again after larger changes.".into(),
    ];
    if !topics.is_empty() {
        overview.extend([String::new(), "## Articles".into(), String::new()]);
        overview.extend(
            topics
                .iter()
                .map(|topic| format!("- **{}**: {}", topic.title, topic.description)),
        );
    }
    let mut articles = vec![Article {
        slug: "index-overview".into(),
        title: "Documentation Overview".into(),
        category: "Overview".into(),
        content: overview.join("\n"),
        order: 0,
        metadata: json!({
            "generationMode": "deterministic",
            "repositoryIds": catalog.repository_ids,
            "chunkCount": catalog.chunk_count(),
            "fileCount": catalog.files.len(),
        }),
        brief: Vec::new(),
    }];
    for topic in topics {
        let mut evidence = Vec::new();
        let mut brief = Vec::new();
        let mut names = Vec::new();
        for (index, &position) in topic.files.iter().enumerate() {
            let file = &catalog.files[position];
            let name = file_name(&file.path);
            if names.len() < 20 && !names.contains(&name) {
                names.push(name);
            }
            if index >= 12 {
                continue;
            }
            let pieces = chunks(&file.content);
            evidence.push(json!({
                "chunkCount": pieces.len(),
                "filePath": file.path,
                "key": format!("{}:{}", file.repository, file.path),
                "repositoryId": file.repository,
            }));
            if index >= 10 {
                continue;
            }
            let excerpts: Vec<String> = pieces
                .into_iter()
                .take(2)
                .map(|range| excerpt(&file.content[range]))
                .filter(|text| !text.is_empty())
                .collect();
            if !excerpts.is_empty() {
                brief.push(format!(
                    "Topic: {}\nInternal source area: {}\nObserved behavior clues: {}",
                    topic.title,
                    file.path,
                    excerpts.join(" ")
                ));
            }
        }
        let names: Vec<String> = names.iter().map(|name| format!("- {name}")).collect();
        let tests = match tests_of(catalog, &topic.parts) {
            0 => "No test file is named after this area.".to_owned(),
            1 => "1 test file is named after this area.".to_owned(),
            count => format!("{count} test files are named after this area."),
        };
        let content = [
            &format!("# {}", topic.title),
            "",
            "## Purpose",
            "",
            &topic.description,
            "",
            "## Main Parts",
            "",
            &names.join("\n"),
            "",
            "## Tests",
            "",
            &tests,
        ]
        .join("\n");
        articles.push(Article {
            slug: topic.slug.clone(),
            title: topic.title.clone(),
            category: topic.category.clone(),
            content,
            order: articles.len(),
            metadata: json!({
                "generationMode": "deterministic",
                "evidenceFiles": evidence,
                "matchedFileCount": topic.files.len(),
                "topic": topic.slug,
            }),
            brief,
        });
    }
    articles
}

struct Tuning {
    limit: usize,
    tone: &'static str,
    prompt: Option<String>,
}

async fn tuning(state: &ServerState) -> Result<Tuning, HttpError> {
    let prompt = read_setting(state, PROMPT_SETTING).await?;
    let raw = read_setting(state, TUNING_SETTING).await?;
    let value: Value = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let limit = value["articleLimit"]
        .as_f64()
        .map_or(ARTICLE_LIMIT, |limit| limit.clamp(1.0, 200.0) as u64);
    Ok(Tuning {
        limit: limit as usize,
        tone: match value["overviewTone"].as_str() {
            Some("detailed") => {
                "Provide richer operational detail, rollout considerations, and user impact."
            }
            Some("concise") => "Keep the article compact and high-signal.",
            _ => "Balance brevity with enough operational context for non-engineering readers.",
        },
        prompt: prompt
            .map(|prompt| prompt.trim().to_owned())
            .filter(|prompt| !prompt.is_empty()),
    })
}

fn overview_prompt(catalog: &Catalog, articles: &[Article], tuning: &Tuning) -> String {
    let topics: Vec<&str> = articles
        .iter()
        .skip(1)
        .map(|article| article.title.as_str())
        .collect();
    let mut lines = vec![
        "Generate a product documentation overview for this platform.".into(),
        "Write a stakeholder-oriented knowledge-base overview.".into(),
        "Audience: product managers, QA leads, support engineers, engineering managers, and new maintainers.".into(),
        "Write concrete documentation, not a code summary. Do not mention file paths, repository names, chunk counts, implementation classes, source evidence, or raw code.".into(),
        "Use this structure: ## What the Platform Does, ## Who Uses It, ## Core Workflows, ## Operational Boundaries, ## When to Regenerate This Knowledge Base.".into(),
        "Every section must include specific platform behavior inferred from the evidence, not generic software-documentation filler.".into(),
        "Return strict JSON with fields: title, contentMarkdown.".into(),
        tuning.tone.to_owned(),
    ];
    if let Some(prompt) = &tuning.prompt {
        lines.push(format!("Additional instruction: {prompt}"));
    }
    lines.push(String::new());
    lines.push("Evidence summary:".into());
    lines.push(format!(
        "The current project evidence covers {} code areas and {} indexed source documents.",
        catalog.repository_ids.len().max(1),
        catalog.paths().len()
    ));
    // Bun named the domains of Veriqorn itself, whatever the project was.
    if !topics.is_empty() {
        lines.push(format!(
            "Domains visible in the evidence: {}.",
            topics.join(", ")
        ));
    }
    let briefs: Vec<&str> = articles
        .iter()
        .flat_map(|article| article.brief.first())
        .map(String::as_str)
        .collect();
    if !briefs.is_empty() {
        lines.push("Internal evidence brief for grounding. Do not expose these source names or snippets in the article:".into());
        lines.push(prefix(&briefs.join("\n"), 7000).to_owned());
    }
    lines.join("\n")
}

fn topic_prompt(article: &Article, tuning: &Tuning) -> String {
    let mut lines = vec![
        "Generate a concrete product knowledge-base article for this platform topic.".into(),
        "Audience: product, QA, support, engineering managers, and maintainers who need to operate or explain the feature.".into(),
        "Do not write a code walkthrough. Do not mention file paths, repository names, classes, functions, chunks, source evidence, or implementation internals.".into(),
        "Do not paste code. Do not include a Source Evidence section. Convert evidence into user-facing product behavior.".into(),
        "Use exactly these sections unless the custom prompt says otherwise:".into(),
        "## Purpose".into(),
        "## User-Visible Behavior".into(),
        "## Primary Workflows".into(),
        "## Configuration and Permissions".into(),
        "## Operational Notes".into(),
        "## Failure Modes and Troubleshooting".into(),
        "## Acceptance Checklist".into(),
        "Each section must contain concrete bullets or short paragraphs based on the evidence. Avoid generic filler such as 'provides insights' unless you name the actual workflow or user outcome.".into(),
        "Return strict JSON with fields: title, contentMarkdown.".into(),
    ];
    if let Some(prompt) = &tuning.prompt {
        lines.push(format!("Additional instruction: {prompt}"));
    }
    lines.extend([
        String::new(),
        format!("Topic: {}", article.title),
        format!("Category: {}", article.category),
        String::new(),
        "Product documentation outline:".into(),
        prefix(&article.content, 3500).to_owned(),
        String::new(),
        "Internal evidence brief for grounding. Use it to infer behavior, but do not expose these source names or snippets in the final article:".into(),
        prefix(&article.brief.join("\n"), 7000).to_owned(),
    ]);
    lines.join("\n")
}

/// The JSON objects in a text, outer ones only.
fn objects(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let (mut depth, mut start, mut string, mut escaped) = (0, 0, false, false);
    for (index, character) in text.char_indices() {
        if string {
            match character {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => string = false,
                _ => {}
            }
            continue;
        }
        match character {
            '"' => string = true,
            '{' => {
                if depth == 0 {
                    start = index;
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    found.push(&text[start..=index]);
                }
            }
            _ => {}
        }
    }
    found
}

fn is_noise(text: &str) -> bool {
    let text = text.trim();
    let lower = text.to_lowercase();
    text.starts_with('{')
        || text.contains("\"contentMarkdown\"")
        || lower.starts_with("here's a thinking process:")
        || lower.starts_with("heres a thinking process:")
        || lower.contains("**analyze user input:**")
        || lower.contains("[output generation]")
}

/// The title and the Markdown of a reply.
fn parse_reply(reply: &str) -> (String, String) {
    let reply = reply.trim();
    let fenced = reply
        .split("```json")
        .skip(1)
        .filter_map(|part| part.split_once("```"))
        .map(|(body, _)| body);
    for candidate in fenced.chain(objects(reply)) {
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(candidate.trim()) {
            let text = |name: &str| object.get(name).and_then(Value::as_str);
            let markdown = text("contentMarkdown")
                .or_else(|| text("content"))
                .or_else(|| text("markdown"));
            return (
                text("title").unwrap_or_default().to_owned(),
                markdown.unwrap_or_default().to_owned(),
            );
        }
    }
    let markdown = if is_noise(reply) { "" } else { reply };
    (String::new(), markdown.to_owned())
}

/// The text of a heading line, in lower case.
fn heading(line: &str) -> Option<String> {
    let text = line.trim_start_matches('#');
    let level = line.len() - text.len();
    ((1..=6).contains(&level) && text.starts_with(char::is_whitespace))
        .then(|| text.trim().to_lowercase())
}

/// Removes what points at the sources: the sections about them, and lines that
/// name an indexed file.
fn sanitize(markdown: &str, paths: &[&str]) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut hidden = false;
    for line in markdown.lines() {
        if let Some(title) = heading(line) {
            hidden = ["source evidence", "key source areas", "internal evidence"]
                .iter()
                .any(|section| title.starts_with(section));
        }
        let names_a_file = paths
            .iter()
            .any(|path| path.contains('/') && line.contains(path));
        if hidden || names_a_file {
            continue;
        }
        if line.is_empty() && lines.last().is_none_or(|last| last.is_empty()) {
            continue;
        }
        lines.push(line);
    }
    lines.join("\n").replace('\0', "").trim().to_owned()
}

/// Drops the title that the article page shows already.
fn without_title(markdown: &str) -> &str {
    let Some((first, rest)) = markdown.split_once('\n') else {
        return markdown;
    };
    if first.starts_with("# ") {
        rest.trim()
    } else {
        markdown
    }
}

fn looks_like_source(text: &str) -> bool {
    let starts = |word: &str| text.lines().any(|line| line.trim_start().starts_with(word));
    let signals = [
        starts("import "),
        starts("export "),
        text.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("const ") && line.contains('=')
        }),
        starts("class "),
        text.contains("=> {"),
        text.lines().any(|line| matches!(line.trim(), "});" | "})")),
    ];
    signals.into_iter().filter(|signal| *signal).count() >= 2
}

fn is_usable(markdown: &str) -> bool {
    let empty_line = |line: &str| line.trim_start_matches('#').trim() == "...";
    markdown.encode_utf16().count() >= 300
        && !looks_like_source(markdown)
        && !is_noise(markdown)
        && !markdown.lines().any(empty_line)
        && markdown.matches("...").count() < 3
}

/// Asks the model for one article and puts its text in place of the fixed one.
/// A reply that cannot be used leaves the fixed text.
async fn ask(
    state: &ServerState,
    config: &LlmConfig,
    article: &mut Article,
    prompt: String,
    paths: &[&str],
) -> Result<(), llm::LlmError> {
    let messages = [
        Message {
            role: "system",
            content: SYSTEM.into(),
        },
        Message {
            role: "user",
            content: format!("/no_think\n{prompt}"),
        },
    ];
    let reply = llm::ask(state, config, &messages, llm::ANSWER_TOKENS).await?;
    let (title, markdown) = parse_reply(&reply.text);
    let markdown = sanitize(&markdown, paths);
    let markdown = without_title(&markdown);
    // An article that stops in the middle is not usable either.
    let usable = !reply.truncated && is_usable(markdown);
    if reply.truncated {
        article.metadata["llmWarning"] = "The reply of the model was cut off".into();
    }
    if usable {
        article.content = markdown.to_owned();
        let title = title.replace('\0', "");
        if !title.trim().is_empty() {
            article.title = prefix(title.trim(), MAX_TITLE).to_owned();
        }
    } else {
        article.content = without_title(&article.content).to_owned();
    }
    article.metadata["generationMode"] = if usable {
        "llm".into()
    } else {
        "llm-invalid-fallback".into()
    };
    article.metadata["model"] = config.model.as_str().into();
    Ok(())
}

/// Writes the articles of the job. When the model fails, the articles it has not
/// written keep their fixed text.
pub(super) async fn write(
    state: &ServerState,
    claim: &Claim,
    catalog: Arc<Catalog>,
) -> Result<Draft, HttpError> {
    let source = catalog.clone();
    let areas = tokio::task::spawn_blocking(move || structure::areas(&source.files))
        .await
        .map_err(HttpError::internal)?;
    let mut warning = None;
    let mut config = match llm::load_config(state).await {
        Ok(config) => config,
        // A key that cannot be read, for example.
        Err(error) if error.status == StatusCode::SERVICE_UNAVAILABLE => {
            warning = Some(error.message.into_owned());
            None
        }
        Err(error) => return Err(error),
    };
    let tuning = tuning(state).await?;
    let limit = tuning.limit.min(MAX_TOPICS);
    let mut topics = topics_of_areas(&areas, limit);
    let model = config.as_ref().map(|config| config.model.clone());
    if let Some(config) = &mut config {
        config.temperature = Some(0.2);
    }
    if let Some(connection) = &config
        && !areas.is_empty()
    {
        jobs::progress(state, claim, 0, 1, "Finding the topics of the project").await?;
        let messages = [
            Message {
                role: "system",
                content: SYSTEM.into(),
            },
            Message {
                role: "user",
                content: format!("/no_think\n{}", grouping_prompt(&catalog, &areas, limit)),
            },
        ];
        match llm::ask(state, connection, &messages, llm::ANSWER_TOKENS).await {
            Ok(reply) => {
                let found = grouped(&reply.text, &areas, limit);
                if !found.is_empty() {
                    topics = found;
                }
            }
            Err(error) => {
                warning = Some(error.to_string());
                config = None;
            }
        }
    }
    let source = catalog.clone();
    let mut articles = tokio::task::spawn_blocking(move || fixed(&source, &topics))
        .await
        .map_err(HttpError::internal)?;
    if let Some(config) = &config {
        let paths = catalog.paths();
        let asked = articles.len();
        let overview = overview_prompt(&catalog, &articles, &tuning);
        for (index, article) in articles.iter_mut().enumerate() {
            let topic = match index {
                0 => "Generating overview article".to_owned(),
                _ => format!("Generating {}", article.title),
            };
            jobs::progress(state, claim, index, asked, &topic).await?;
            let prompt = match index {
                0 => overview.clone(),
                _ => topic_prompt(article, &tuning),
            };
            if let Err(error) = ask(state, config, article, prompt, &paths).await {
                warning = Some(error.to_string());
                break;
            }
        }
    }
    if let Some(warning) = &warning {
        for article in &mut articles {
            if article.metadata["generationMode"] == "deterministic" {
                article.metadata["generationMode"] = "deterministic-fallback".into();
                article.metadata["llmWarning"] = warning.as_str().into();
                if let Some(model) = &model {
                    article.metadata["model"] = model.as_str().into();
                }
            }
        }
    }
    let count = articles.len();
    jobs::progress(state, claim, count, count, "Preparing articles").await?;
    Ok(Draft { articles, warning })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::server::ai::structure::file;

    fn catalog(paths: &[&str]) -> Catalog {
        Catalog {
            generated_at: String::new(),
            repository_ids: vec!["app".into()],
            files: paths.iter().map(|path| file(path, "")).collect(),
        }
    }

    #[test]
    fn topics_are_the_parts_of_the_project() {
        let catalog = catalog(&[
            "src/orders/create.ts",
            "src/orders/cancel.ts",
            "src/shipping/label.ts",
            "test/orders.spec.ts",
        ]);
        let areas = structure::areas(&catalog.files);
        let topics = topics_of_areas(&areas, 5);
        let slugs: Vec<_> = topics.iter().map(|topic| topic.slug.as_str()).collect();
        assert_eq!(slugs, ["orders", "shipping"]);
        let articles = fixed(&catalog, &topics);
        assert!(articles[0].content.contains("**Orders**"));
        let orders = &articles[1].content;
        assert!(orders.contains("- Cancel\n- Create"), "{orders}");
        assert!(orders.contains("1 test file is named after"), "{orders}");
        assert!(articles[2].content.contains("No test file"));
    }

    #[test]
    fn a_model_puts_known_parts_together() {
        let catalog = catalog(&["src/orders/create.ts", "src/shipping/label.ts"]);
        let areas = structure::areas(&catalog.files);
        let reply = r#"Here: {"topics": [
            {"title": "Fulfilment", "category": "Shop", "description": "From order to parcel.",
             "parts": ["orders", "Shipping", "Billing"]},
            {"title": "Fulfilment", "parts": ["Orders"]},
            {"title": "Made up", "parts": ["Billing"]},
            {"parts": ["Orders"]}]}"#;
        let topics = grouped(reply, &areas, 5);
        let found: Vec<_> = topics
            .iter()
            .map(|topic| (topic.slug.as_str(), topic.files.len()))
            .collect();
        assert_eq!(found, [("fulfilment", 2), ("fulfilment-2", 1)]);
        assert_eq!(topics[0].parts, ["Orders", "Shipping"]);
        assert!(grouped("no topics", &areas, 5).is_empty());
    }

    #[test]
    fn a_reply_is_read_from_json_or_taken_as_markdown() {
        let fenced = "Thoughts.\n```json\n{\"title\": \"T\", \"content\": \"Body\"}\n```";
        assert_eq!(parse_reply(fenced), ("T".into(), "Body".into()));
        let inline = "ok {\"contentMarkdown\": \"a } b\"} done";
        assert_eq!(parse_reply(inline), (String::new(), "a } b".into()));
        assert_eq!(parse_reply("## Purpose\nText").1, "## Purpose\nText");
        assert_eq!(parse_reply("{broken").1, "");
    }

    #[test]
    fn references_to_sources_are_removed() {
        let text = "# Title\n\n## Purpose\nKeep.\nSee src/pay/card.rs here.\n\n\n\n## Source Evidence\n- a\n### More\nb";
        let clean = sanitize(text, &["src/pay/card.rs"]);
        assert_eq!(clean, "# Title\n\n## Purpose\nKeep.\n\n### More\nb");
        assert_eq!(without_title(&clean), "## Purpose\nKeep.\n\n### More\nb");
    }

    #[test]
    fn unusable_replies_are_recognized() {
        let prose = "A sentence about the product. ".repeat(12);
        assert!(is_usable(&prose));
        assert!(!is_usable("short"));
        assert!(!is_usable(&format!("{prose}\n## ...\n")));
        assert!(!is_usable(&format!("import a\nconst b = 1\n{prose}")));
    }

    #[test]
    fn an_excerpt_leaves_code_blocks_and_imports_out() {
        let text = "import x from 'y';\n```\nsecret\n```\n// Cards are charged once, even when the client retries the request. ok";
        assert_eq!(
            excerpt(text),
            "// Cards are charged once, even when the client retries the request."
        );
        assert_eq!(excerpt("important { note }"), "important note");
    }
}
