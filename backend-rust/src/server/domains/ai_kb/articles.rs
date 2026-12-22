//! Writes the articles: a fixed text for each topic that has sources, which the
//! configured language model turns into an article about this project.

use super::jobs::{self, Claim};
use crate::server::{
    ai::{
        catalog::{Catalog, SourceFile, chunks},
        prefix, read_setting,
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
const SYSTEM: &str = "You generate concise stakeholder-facing product knowledge-base articles from indexed engineering evidence. Do not include reasoning. Respond only as JSON.";

pub(super) struct Article {
    pub slug: &'static str,
    pub title: String,
    category: &'static str,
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

/// A topic of the knowledge base. Its sources are the files whose path matches.
struct Topic {
    slug: &'static str,
    title: &'static str,
    category: &'static str,
    description: &'static str,
    outcome: &'static str,
    patterns: &'static [&'static str],
}

#[rustfmt::skip]
const TOPICS: &[Topic] = &[
    Topic {
        slug: "platform-overview",
        title: "Platform Overview",
        category: "Overview",
        description: "Explains what the platform does, who uses it, and how the major application areas fit together.",
        outcome: "Help a new stakeholder understand the platform's purpose, main user journeys, and operational boundaries without reading implementation details.",
        patterns: &["backend/src/routes", "backend/src/services", "frontend/src/routes", "packages/contracts"],
    },
    Topic {
        slug: "test-results-and-allure-import",
        title: "Test Results and Allure Import",
        category: "Quality Intelligence",
        description: "Documents how test runs, uploaded Allure data, results, steps, and attachments enter the platform.",
        outcome: "Explain how test evidence becomes usable quality intelligence for QA, product, support, and engineering teams.",
        patterns: &["allure", "test-result", "test-run", "upload", "artifact", "attachment"],
    },
    Topic {
        slug: "coverage-and-dashboard-analytics",
        title: "Coverage and Dashboard Analytics",
        category: "Quality Intelligence",
        description: "Describes coverage ingestion, dashboard metrics, trends, and stakeholder reporting behavior.",
        outcome: "Show how coverage and dashboard data help teams understand release readiness, risk, and quality trends.",
        patterns: &["coverage", "dashboard", "metrics", "trend"],
    },
    Topic {
        slug: "ai-analysis-and-chat",
        title: "AI Analysis and Chat",
        category: "AI",
        description: "Explains AI failure analysis, chat workflows, LLM configuration, and how evidence is assembled.",
        outcome: "Clarify how users configure AI, what evidence the assistant can use, and what limitations operators should expect.",
        patterns: &["ai", "llm", "chat", "failure", "analysis"],
    },
    Topic {
        slug: "repository-indexing-and-rag",
        title: "Repository Indexing and Retrieval",
        category: "AI",
        description: "Documents repository configuration, indexing jobs, chunk generation, retrieval cache, and RAG evidence.",
        outcome: "Explain how repository knowledge is prepared, refreshed, and retrieved for AI-backed workflows.",
        patterns: &["indexing", "repository", "retrieval", "rag", "mcp"],
    },
    Topic {
        slug: "knowledge-base-generation",
        title: "Knowledge Base Generation",
        category: "AI",
        description: "Explains how indexed evidence is transformed into stakeholder-facing knowledge-base articles.",
        outcome: "Describe how the platform turns project evidence into readable documentation and how users should operate the generation flow.",
        patterns: &["kb", "knowledge", "generation"],
    },
    Topic {
        slug: "projects-users-and-access-control",
        title: "Projects, Users, and Access Control",
        category: "Administration",
        description: "Describes project scoping, memberships, roles, sessions, API keys, and access control boundaries.",
        outcome: "Make project isolation, user administration, and permission behavior clear for admins and maintainers.",
        patterns: &["project", "membership", "user", "auth", "api-key", "session", "access"],
    },
    Topic {
        slug: "notifications-and-reruns",
        title: "Notifications and Reruns",
        category: "Operations",
        description: "Documents notification delivery, rerun orchestration, and operational follow-up loops.",
        outcome: "Explain how teams are alerted about important outcomes and how reruns support investigation and recovery.",
        patterns: &["notification", "rerun"],
    },
    Topic {
        slug: "frontend-workflows",
        title: "Frontend Workflows",
        category: "User Experience",
        description: "Explains the main UI workflows, settings screens, project views, and runtime behavior.",
        outcome: "Help readers understand the product experience, where common tasks live, and how UI state reflects long-running processes.",
        patterns: &["frontend/src/routes", "frontend/src/components", "runtime", "settings"],
    },
    Topic {
        slug: "deployment-and-runtime-configuration",
        title: "Deployment and Runtime Configuration",
        category: "Operations",
        description: "Summarizes runtime configuration, Docker packaging, service startup, and environment dependencies.",
        outcome: "Explain the runtime setup, required services, local development caveats, and operational configuration risks.",
        patterns: &["docker", "config", "runtime", "server", "database"],
    },
];

/// The words of a path: `src/aiChat.ts` has `src`, `ai`, `chat` and `ts`.
fn words(path: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut lower = false;
    for character in path.chars() {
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

/// Whether a file belongs to a topic. A short pattern must be a whole word:
/// `ai` is not in `container`, nor `rag` in `storage`.
fn matches(topic: &Topic, path: &str) -> bool {
    let words = words(path);
    let path = path.to_lowercase();
    topic.patterns.iter().any(|pattern| {
        if pattern.len() <= 3 {
            words.iter().any(|word| word == pattern)
        } else {
            path.contains(pattern)
        }
    })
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

/// The articles without a language model.
fn fixed(catalog: &Catalog) -> Vec<Article> {
    let mut files: Vec<&SourceFile> = catalog.files.iter().collect();
    files.sort_by_cached_key(|file| {
        (
            file.path.to_lowercase(),
            file.path.clone(),
            file.repository.clone(),
        )
    });
    let mut articles = vec![Article {
        slug: "index-overview",
        title: "Documentation Overview".into(),
        category: "Overview",
        content: [
            "# Documentation Overview",
            "",
            "This knowledge base explains the platform as a product: what each area does, how users operate it, and what teams should watch during support, QA, and release workflows.",
            "",
            "The articles are generated from the current project evidence, but they intentionally avoid code references so they can be used by product, QA, support, and engineering stakeholders.",
            "",
            "Use this documentation as a working product handbook. Regenerate it after meaningful changes to test ingestion, AI settings, indexing, project access, deployment, or user-facing workflows.",
        ]
        .join("\n"),
        order: 0,
        metadata: json!({
            "generationMode": "deterministic",
            "repositoryIds": catalog.repository_ids,
            "chunkCount": catalog.chunk_count(),
            "fileCount": catalog.files.len(),
        }),
        brief: Vec::new(),
    }];
    for topic in TOPICS {
        let matching: Vec<&SourceFile> = files
            .iter()
            .copied()
            .filter(|file| matches(topic, &format!("{}/{}", file.repository, file.path)))
            .collect();
        if matching.is_empty() {
            continue;
        }
        let mut evidence = Vec::new();
        let mut brief = Vec::new();
        for (index, file) in matching.iter().take(12).enumerate() {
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
        let content = [
            &format!("# {}", topic.title),
            "",
            "## Purpose",
            "",
            topic.description,
            "",
            topic.outcome,
            "",
            "## User-Visible Behavior",
            "",
            user_behavior(topic.slug),
            "",
            "## Important Workflows",
            "",
            workflows(topic.slug),
            "",
            "## Operational Notes",
            "",
            operational_notes(topic.slug),
            "",
            "## Test and Risk Hints",
            "",
            risks(topic.slug),
        ]
        .join("\n");
        articles.push(Article {
            slug: topic.slug,
            title: topic.title.into(),
            category: topic.category,
            content,
            order: articles.len(),
            metadata: json!({
                "generationMode": "deterministic",
                "evidenceFiles": evidence,
                "matchedFileCount": matching.len(),
                "topic": topic.slug,
            }),
            brief,
        });
    }
    articles
}

fn user_behavior(topic: &str) -> &'static str {
    match topic {
        "ai-analysis-and-chat" => {
            "Users configure a local or remote LLM, ask project-aware questions, and receive analysis grounded in indexed repository and test evidence rather than generic model output."
        }
        "deployment-and-runtime-configuration" => {
            "Operators start the platform as a coordinated service stack. Runtime configuration controls backend, frontend, storage, database, and AI-provider connectivity."
        }
        "knowledge-base-generation" => {
            "Users trigger generation from the current index and see the knowledge base replaced after the job completes, preserving the previous articles while generation is running."
        }
        "notifications-and-reruns" => {
            "Teams receive follow-up signals for important test outcomes and can coordinate rerun workflows without manually reconstructing the failed execution context."
        }
        "test-results-and-allure-import" => {
            "Users upload or import test execution data and then browse normalized runs, results, steps, attachments, and status history inside the platform."
        }
        "platform-overview" => {
            "The platform combines quality reporting, repository intelligence, AI-assisted analysis, and project administration in one workflow."
        }
        _ => {
            "Users interact with this area through project-scoped workflows that convert indexed technical evidence into operational product behavior."
        }
    }
}

fn workflows(topic: &str) -> &'static str {
    match topic {
        "ai-analysis-and-chat" => {
            "- Save and test LLM settings.\n- Build or refresh the repository index.\n- Use indexed evidence during chat and failure analysis.\n- Review generated answers with linked project context."
        }
        "deployment-and-runtime-configuration" => {
            "- Load environment settings.\n- Start dependent services in order.\n- Expose backend and frontend endpoints.\n- Keep runtime URLs aligned with Docker and local-provider networking."
        }
        "knowledge-base-generation" => {
            "- Read the latest index catalog.\n- Build documentation topics from repository evidence.\n- Ask the LLM to expand topics into stakeholder-facing articles.\n- Replace existing articles transactionally after completion."
        }
        "notifications-and-reruns" => {
            "- Detect result or run events.\n- Build notification payloads.\n- Dispatch configured delivery channels.\n- Track rerun jobs and individual rerun items."
        }
        "test-results-and-allure-import" => {
            "- Accept uploaded artifacts.\n- Parse Allure-compatible result files.\n- Persist runs, results, steps, and attachments.\n- Make normalized history available for dashboards and analysis."
        }
        _ => {
            "- Collect project-scoped data.\n- Normalize it into platform entities.\n- Expose it through API and UI workflows.\n- Reuse the same evidence for reporting and AI-assisted features."
        }
    }
}

fn operational_notes(topic: &str) -> &'static str {
    match topic {
        "ai-analysis-and-chat" => {
            "Local providers such as LM Studio and Ollama require container-reachable endpoints. Connection tests should use the values currently typed in the UI before saving."
        }
        "deployment-and-runtime-configuration" => {
            "Docker networking differs from host networking. Local AI endpoints normally need host aliases from containers while browser-visible URLs can still use localhost."
        }
        "knowledge-base-generation" => {
            "Generation is intentionally asynchronous. Progress is stored separately from articles, and articles are replaced only after the job has a complete article set."
        }
        "notifications-and-reruns" => {
            "Delivery and rerun flows should be idempotent enough to tolerate retries, partial failures, and delayed external systems."
        }
        "test-results-and-allure-import" => {
            "Large imports should preserve attachment references and avoid blocking interactive UI workflows while files are normalized."
        }
        _ => {
            "This area depends on consistent project scoping, clear status reporting, and predictable persistence so long-running workflows remain visible to users."
        }
    }
}

fn risks(topic: &str) -> &'static str {
    match topic {
        "ai-analysis-and-chat" => {
            "Validate provider configuration, missing API keys, local endpoint reachability, and empty retrieval evidence. Poor LLM output should fall back safely rather than saving raw model reasoning."
        }
        "deployment-and-runtime-configuration" => {
            "Watch for stale environment values, wrong hostnames inside containers, port conflicts, and configuration that works on the host but not from the backend container."
        }
        "knowledge-base-generation" => {
            "Test interrupted jobs, invalid LLM responses, progress reporting, transactional article replacement, and cache invalidation after completion."
        }
        "notifications-and-reruns" => {
            "Test duplicate delivery prevention, failed webhook or channel calls, rerun queue consistency, and user visibility when jobs are already running."
        }
        "test-results-and-allure-import" => {
            "Test malformed archives, missing attachments, duplicate result identifiers, large report uploads, and partial import rollback behavior."
        }
        _ => {
            "Test empty data, stale cache, interrupted jobs, permission boundaries, and user feedback when a background operation cannot complete."
        }
    }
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
    let mut articles = tokio::task::spawn_blocking(move || fixed(&source))
        .await
        .map_err(HttpError::internal)?;
    let mut warning = None;
    let config = match llm::load_config(state).await {
        Ok(config) => config,
        // A key that cannot be read, for example.
        Err(error) if error.status == StatusCode::SERVICE_UNAVAILABLE => {
            warning = Some(error.message.into_owned());
            None
        }
        Err(error) => return Err(error),
    };
    if let Some(mut config) = config {
        config.temperature = Some(0.2);
        let tuning = tuning(state).await?;
        let paths = catalog.paths();
        let asked = articles.len().min(tuning.limit.saturating_add(1));
        let overview = overview_prompt(&catalog, &articles, &tuning);
        for (index, article) in articles.iter_mut().take(asked).enumerate() {
            let topic = match index {
                0 => "Generating overview article".to_owned(),
                _ => format!("Generating {}", article.title),
            };
            jobs::progress(state, claim, index, asked, &topic).await?;
            let prompt = match index {
                0 => overview.clone(),
                _ => topic_prompt(article, &tuning),
            };
            if let Err(error) = ask(state, &config, article, prompt, &paths).await {
                warning = Some(error.to_string());
                break;
            }
        }
        for article in articles.iter_mut().skip(asked) {
            article.metadata["generationMode"] = "deterministic-overflow".into();
            article.metadata["model"] = config.model.as_str().into();
        }
    }
    if let Some(warning) = &warning {
        for article in &mut articles {
            if article.metadata["generationMode"] == "deterministic" {
                article.metadata["generationMode"] = "deterministic-fallback".into();
                article.metadata["llmWarning"] = warning.as_str().into();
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

    fn topic(slug: &str) -> &'static Topic {
        TOPICS.iter().find(|topic| topic.slug == slug).unwrap()
    }

    #[test]
    fn a_short_pattern_must_be_a_word_of_the_path() {
        let ai = topic("ai-analysis-and-chat");
        assert!(matches(ai, "repo/src/ai/model.ts") && matches(ai, "repo/aiChat.ts"));
        assert!(!matches(ai, "repo/container/main.ts"));
        let rag = topic("repository-indexing-and-rag");
        assert!(matches(rag, "app/rag_store.py") && !matches(rag, "app/storage.py"));
        assert_eq!(words("a-b/CdEf.ts"), ["a", "b", "cd", "ef", "ts"]);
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
