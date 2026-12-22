//! Explains failed test results with evidence from the sources, the connectors
//! and the history, and with the configured model. [`result_chat`] takes the
//! questions about one of them.

mod result_chat;

use super::runs::results;

use crate::{
    ai_results::{self, StoredFailureAnalysis},
    failure_synthesis::{self, PromptEvidence, PromptInput},
    server::{
        ai::{
            connectors::{self, Subject},
            may_view, prefix,
            search::{self, Query, stack_hints},
            to_fixed,
        },
        auth::{
            CurrentUser,
            project::{self, DEFAULT_PROJECT_ID, ProjectRole},
        },
        error::HttpError,
        http::{JsonBody, Reply, ok},
        llm,
        routes::Routes,
        state::ServerState,
        timestamps::{now, publish},
    },
};
use axum::{
    extract::{Path, State},
    http::Method,
};
use serde_json::{Value, json};
use uuid::Uuid;

const INSTRUCTION: &str = "You are a senior test reliability engineer analyzing automated test failures. Use the provided evidence first. Respond strictly as compact JSON with fields: summary (string), likelyRootCauses (string[3..5]), confidence (0..1).";
/// The model that is named when no language model has answered.
const NO_MODEL: &str = "deterministic-evidence-v1";
const MAX_SUMMARY: usize = 8000;
const MAX_CAUSES: usize = 10;

pub fn routes() -> Routes {
    const ANALYZE: &str = "/api/v1/ai/failure-analyses";
    const STORED: &str = "/api/v1/ai/failure-analyses/by-result/{resultId}";
    Routes::default()
        .post(ANALYZE, analyze)
        .get(STORED, stored)
        .post("/api/v1/ai-analysis/failures/analyze", analyze)
        .get("/api/v1/ai-analysis/failures/stored/{resultId}", stored)
        .merge(result_chat::routes())
        .legacy(
            Method::POST,
            "/ai-analysis/failures/analyze",
            ANALYZE,
            analyze,
        )
        .legacy(
            Method::GET,
            "/ai-analysis/failures/stored/{resultId}",
            STORED,
            stored,
        )
}

/// A test result that the user may see.
struct ResultContext {
    /// The id as PostgreSQL writes it.
    result_id: String,
    run_id: i32,
    project_id: String,
}

/// Finds a test result and checks that the user is a member of its project.
async fn result_context(
    state: &ServerState,
    user: &CurrentUser,
    result_id: &str,
) -> Result<ResultContext, HttpError> {
    let not_found = || HttpError::not_found("TEST_RESULT_NOT_FOUND", "Test result not found");
    let result_id = Uuid::parse_str(result_id.trim()).map_err(|_| not_found())?;
    let result_id = result_id.to_string();
    let row = state
        .db()
        .await?
        .query_opt(
            r#"SELECT run.id, coalesce(run."projectId", $2)
               FROM public.test_result AS result
               JOIN public.test_run AS run ON run.id = result."testRunId"
               WHERE result.id = $1::text::uuid"#,
            &[&result_id, &DEFAULT_PROJECT_ID],
        )
        .await?
        .ok_or_else(not_found)?;
    let grant = project::grant(state, user, row.get(1)).await?;
    grant.require_active()?;
    grant.require(ProjectRole::Viewer)?;
    Ok(ResultContext {
        result_id,
        run_id: row.get(0),
        project_id: grant.project_id,
    })
}

async fn stored(
    user: CurrentUser,
    Path(result_id): Path<String>,
    State(state): State<ServerState>,
) -> Result<Reply, HttpError> {
    let context = result_context(&state, &user, &result_id).await?;
    let db = state.db().await?;
    let analysis = ai_results::latest(
        &**db,
        &context.project_id,
        context.run_id,
        &context.result_id,
    )
    .await?
    .ok_or_else(|| {
        HttpError::not_found("ANALYSIS_NOT_FOUND", "No analysis found for this result")
    })?;
    Ok(ok(publish(analysis, &["generatedAt"])))
}

/// What the client knows about the failure. Fields of a wrong type are ignored.
struct Failure {
    run_id: String,
    allure_id: Option<String>,
    test_name: String,
    message: String,
    stack_trace: String,
    repositories: Vec<String>,
    top_k: Option<usize>,
    with_connectors: bool,
    with_history: bool,
    with_logs: bool,
    with_trace: bool,
}

impl Failure {
    fn parse(body: &Value) -> Self {
        let text = |name: &str| {
            let text = body[name].as_str().unwrap_or_default();
            text.replace('\0', "").trim().to_owned()
        };
        let test_name = text("testName");
        Self {
            run_id: body["runId"].as_i64().unwrap_or_default().to_string(),
            allure_id: Some(text("allureId")).filter(|id| !id.is_empty()),
            test_name: if test_name.is_empty() {
                "unknown test".into()
            } else {
                test_name
            },
            message: text("failureMessage"),
            stack_trace: text("stackTrace"),
            repositories: {
                let ids = body["repositoryIds"].as_array().into_iter().flatten();
                ids.filter_map(Value::as_str).map(str::to_owned).collect()
            },
            top_k: body["topK"].as_f64().map(|count| count as usize),
            with_connectors: body["includeConnectors"] != false,
            with_history: body["includeHistory"] == true,
            with_logs: body["includeLogs"] == true,
            with_trace: body["includeTrace"] == true,
        }
    }
}

struct Evidence {
    source: &'static str,
    title: String,
    uri: String,
    relevance: f64,
    snippet: Option<String>,
}

impl Evidence {
    fn to_json(&self) -> Value {
        let mut value = json!({
            "source": self.source,
            "title": self.title,
            "uri": self.uri,
            "relevanceScore": self.relevance,
        });
        if let Some(snippet) = &self.snippet {
            value["snippet"] = snippet.as_str().into();
        }
        value
    }
}

async fn analyze(
    user: CurrentUser,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let result_id = body["resultId"].as_str().unwrap_or_default().trim();
    let context = if result_id.is_empty() {
        None
    } else {
        Some(result_context(&state, &user, result_id).await?)
    };
    let mut failure = Failure::parse(&body);
    if let Some(context) = &context {
        failure.run_id = context.run_id.to_string();
    }
    // A local model may need longer than the client or a proxy waits. The
    // analysis is stored all the same, and the client finds it later.
    let analysis = tokio::spawn(async move { run(&state, &user, context, &failure).await });
    Ok(ok(analysis.await.map_err(HttpError::internal)??))
}

async fn run(
    state: &ServerState,
    user: &CurrentUser,
    context: Option<ResultContext>,
    failure: &Failure,
) -> Result<Value, HttpError> {
    let mut warnings = Vec::new();
    if failure.message.is_empty() && failure.stack_trace.is_empty() {
        warnings.push(
            "No failure message or stack trace provided; analysis is based on test name only."
                .to_owned(),
        );
    }
    let project = context.as_ref().map(|context| context.project_id.as_str());
    let mut evidence = from_repositories(state, user, project, failure, &mut warnings).await?;
    let average = {
        let best: Vec<f64> = evidence.iter().take(2).map(|item| item.relevance).collect();
        (!best.is_empty()).then(|| best.iter().sum::<f64>() / best.len() as f64)
    };
    if failure.with_connectors
        && let Some(question) = question(state, user, context.as_ref(), failure).await?
    {
        evidence.extend(from_connectors(state, &question, &mut warnings).await);
    }
    let result_id = context.as_ref().map(|context| context.result_id.as_str());
    evidence.extend(from_failure(failure, result_id, &mut warnings));
    if failure.with_history {
        let history = match project {
            Some(project) => history(state, project, &failure.test_name).await?,
            None => Vec::new(),
        };
        evidence.push(from_history(&history, failure, result_id, average));
    }
    evidence.sort_by(|a, b| {
        b.relevance
            .total_cmp(&a.relevance)
            .then_with(|| (a.source, &a.title).cmp(&(b.source, &b.title)))
    });
    evidence.truncate(failure.top_k.unwrap_or(12).clamp(1, 50));

    let known: Vec<_> = evidence
        .iter()
        .map(|item| failure_synthesis::Evidence {
            title: item.title.clone(),
            source: item.source.to_owned(),
        })
        .collect();
    let (mut summary, mut causes) = failure_synthesis::synthesis(&failure.run_id, &known);
    let mut confidence = confidence(&evidence);
    let mut model = NO_MODEL.to_owned();
    match ask(state, failure, &evidence).await {
        Ok(answer) => {
            let reply = Reading::parse(&answer.text);
            // A JSON document that ends early is no summary.
            if reply.unfinished || answer.truncated && reply.plain && answer.text.contains('{') {
                let why = if answer.truncated {
                    " because it reached the output limit"
                } else {
                    ""
                };
                warnings.push(format!(
                    "The LLM answer is incomplete{why}; deterministic evidence analysis returned instead."
                ));
            } else {
                model = answer.model;
                if !reply.summary.is_empty() {
                    summary = reply.summary;
                    if answer.truncated && reply.plain {
                        summary.push_str(llm::CUT_OFF);
                    }
                }
                if !reply.causes.is_empty() {
                    causes = reply.causes;
                }
                confidence = reply.confidence.map_or(confidence, clamp);
                if answer.truncated {
                    warnings.push(
                        "The LLM answer was cut off at its output limit; the analysis may be incomplete."
                            .into(),
                    );
                }
            }
        }
        Err(reason) => warnings.push(format!(
            "LLM call failed; deterministic evidence analysis returned instead. {reason}"
        )),
    }
    let mut analysis = StoredFailureAnalysis {
        allure_id: failure
            .allure_id
            .as_ref()
            .map(|id| prefix(id, 255).to_owned()),
        summary,
        likely_root_causes: causes,
        confidence,
        evidence: evidence.iter().map(Evidence::to_json).collect(),
        warnings,
        model: prefix(&model, 255).to_owned(),
    };
    if let Some(context) = context {
        let role = ProjectRole::Viewer;
        let project = &context.project_id;
        let mut db = state.db().await?;
        let transaction = db.transaction().await?;
        project::confirm_active(&transaction, user, project, role).await?;
        let (run_id, result_id) = (context.run_id, &context.result_id);
        let id = ai_results::store(&*transaction, project, run_id, result_id, &analysis).await?;
        transaction.commit().await?;
        if id.is_none() {
            let warning = "The analysis was not stored: the test result is gone.";
            analysis.warnings.push(warning.into());
        }
    }
    Ok(json!({
        "summary": analysis.summary,
        "likelyRootCauses": analysis.likely_root_causes,
        "confidence": analysis.confidence,
        "evidence": analysis.evidence,
        "generatedAt": now(),
        "warnings": analysis.warnings,
        "model": analysis.model,
    }))
}

fn single_line(parts: &[&str]) -> String {
    let words = parts.iter().flat_map(|part| part.split_whitespace());
    words.collect::<Vec<_>>().join(" ")
}

/// Searches the index of the project of the result, never of another one: every
/// member sees the stored analysis. A question without a result is about the
/// system project, for a user who may see its sources.
async fn from_repositories(
    state: &ServerState,
    user: &CurrentUser,
    project: Option<&str>,
    failure: &Failure,
    warnings: &mut Vec<String>,
) -> Result<Vec<Evidence>, HttpError> {
    let searched = match project {
        Some(project) => Some(project),
        None => {
            let system = DEFAULT_PROJECT_ID;
            may_view(state, user, system).await?.then_some(system)
        }
    };
    let (path_hints, symbol_hints) = stack_hints(&failure.stack_trace);
    let trace = prefix(&failure.stack_trace, 2000);
    let query = Query {
        text: single_line(&[&failure.test_name, &failure.message, trace]),
        top_k: Some(failure.top_k.unwrap_or(8)),
        path_hints,
        symbol_hints,
        repositories: failure.repositories.clone(),
        ..Query::default()
    };
    let items = match searched {
        Some(project) => search::search(state, project, query).await?.items,
        None => Vec::new(),
    };
    if items.is_empty() {
        warnings.push("No repository evidence found in the active AI index catalog.".into());
    }
    let evidence = items.into_iter().map(|item| {
        let place = match item.lines {
            Some((start, end)) => format!("L{start}-L{end}"),
            None => format!("chunk={}", item.chunk_index),
        };
        Evidence {
            source: "repository",
            uri: format!("repo://{}/{}#{place}", item.repository, item.path),
            title: item.path,
            relevance: item.relevance,
            snippet: Some(item.snippet.replace('\0', "")),
        }
    });
    Ok(evidence.collect())
}

/// What to ask the connectors. They serve all projects with the credentials of
/// the installation, so only an administrator may ask them anything. For
/// everyone else the question is the stored result, whatever the client sent.
async fn question(
    state: &ServerState,
    user: &CurrentUser,
    context: Option<&ResultContext>,
    failure: &Failure,
) -> Result<Option<Subject>, HttpError> {
    if user.is_admin() {
        let name = match failure.test_name.as_str() {
            "unknown test" => "",
            name => name,
        };
        return Ok(Subject::new(name, &failure.message));
    }
    let Some(context) = context else {
        return Ok(None);
    };
    let (project, result) = (&context.project_id, &context.result_id);
    let stored = results::failure(state, project, context.run_id, result).await?;
    Ok(stored.and_then(|[name, message, _]| Subject::new(&name, &message)))
}

async fn from_connectors(
    state: &ServerState,
    question: &Subject,
    warnings: &mut Vec<String>,
) -> Vec<Evidence> {
    let (items, problems) = connectors::evidence(state, question).await;
    warnings.extend(problems);
    items
        .into_iter()
        .map(|item| Evidence {
            source: item.source,
            title: item.title.replace('\0', ""),
            uri: item.uri,
            relevance: 0.64,
            snippet: Some(item.snippet.replace('\0', "")),
        })
        .collect()
}

fn place(kind: &str, failure: &Failure, result_id: Option<&str>) -> String {
    let result_id = result_id.unwrap_or("unknown");
    format!("{kind}://runs/{}/results/{result_id}", failure.run_id)
}

/// The stack trace and the message themselves, when the client asks for them.
fn from_failure(
    failure: &Failure,
    result_id: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<Evidence> {
    let mut evidence = Vec::new();
    for (wanted, source, title, text, relevance, missing) in [
        (
            failure.with_trace,
            "trace",
            "Execution stack trace context",
            &failure.stack_trace,
            0.57,
            "Trace evidence requested but stack trace is empty.",
        ),
        (
            failure.with_logs,
            "logs",
            "Failure message log context",
            &failure.message,
            0.52,
            "Log evidence requested but failure message is empty.",
        ),
    ] {
        if wanted && text.is_empty() {
            warnings.push(missing.into());
        } else if wanted {
            evidence.push(Evidence {
                source,
                title: title.into(),
                uri: place(source, failure, result_id),
                relevance,
                snippet: Some(prefix(text, 1000).to_owned()),
            });
        }
    }
    evidence
}

/// The status and the start of the last results of a test, the newest first.
async fn history(
    state: &ServerState,
    project: &str,
    test_name: &str,
) -> Result<Vec<(String, String)>, HttpError> {
    let rows = state
        .db()
        .await?
        .query(
            r#"SELECT result.status::text,
                      to_char(result."startTime", 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
               FROM public.test_result AS result
               JOIN public.test_run AS run ON run.id = result."testRunId"
               WHERE result.name = $1 AND coalesce(run."projectId", $3) = $2
               ORDER BY result."startTime" DESC, result.id LIMIT 20"#,
            &[&test_name, &project, &DEFAULT_PROJECT_ID],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// `average` is the relevance of the best evidence from the repositories.
fn from_history(
    history: &[(String, String)],
    failure: &Failure,
    result_id: Option<&str>,
    average: Option<f64>,
) -> Evidence {
    let uri = place("history", failure, result_id);
    if history.is_empty() {
        let name = result_id.unwrap_or(&failure.test_name);
        return Evidence {
            source: "history",
            title: format!("Recent failure history ({name})"),
            uri,
            relevance: clamp(average.unwrap_or(0.46).clamp(0.25, 0.88)),
            snippet: None,
        };
    }
    let failed = |status: &str| status == "failed" || status == "broken";
    let total = history.len();
    let passed = history.iter().filter(|(status, _)| status == "passed");
    let percent = to_fixed(passed.count() as f64 * 100.0 / total as f64, 0);
    let streak = history.iter().take_while(|(status, _)| failed(status));
    let streak = streak.count();
    let recent = &history[..total.min(5)];
    let changes = recent.windows(2).filter(|pair| pair[0].0 != pair[1].0);
    let flaky = changes.count() >= 2;
    let lines = history.iter().take(10);
    let lines: Vec<_> = lines
        .map(|(status, at)| format!("{at}: {status}"))
        .collect();
    Evidence {
        source: "history",
        title: format!(
            "History: {total} runs, {percent}% pass rate, {streak} consecutive failures{}",
            if flaky { " (flaky)" } else { "" }
        ),
        uri,
        relevance: match (flaky, streak) {
            (true, _) => 0.85,
            (_, 4..) => 0.8,
            _ => 0.6,
        },
        snippet: Some(lines.join("\n")),
    }
}

fn clamp(value: f64) -> f64 {
    to_fixed(value.clamp(0.0, 1.0), 2)
}

fn confidence(evidence: &[Evidence]) -> f64 {
    if evidence.is_empty() {
        return 0.25;
    }
    let sum: f64 = evidence.iter().map(|item| item.relevance).sum();
    clamp((sum / evidence.len() as f64).min(0.95))
}

async fn ask(
    state: &ServerState,
    failure: &Failure,
    evidence: &[Evidence],
) -> Result<llm::Answer, String> {
    let mut config = match llm::load_config(state).await {
        Ok(Some(config)) => config,
        Ok(None) => return Err("LLM is not configured".into()),
        Err(error) => return Err(error.message.into_owned()),
    };
    config.temperature = Some(0.2);
    let prompt = failure_synthesis::prompt(&PromptInput {
        project_id: String::new(),
        test_run_id: 0,
        result_id: String::new(),
        test_name: prefix(&failure.test_name, 2000).to_owned(),
        failure_message: prefix(&failure.message, 2000).to_owned(),
        stack_trace: prefix(&failure.stack_trace, 4000).to_owned(),
        evidence: evidence
            .iter()
            .map(|item| PromptEvidence {
                source: item.source.to_owned(),
                title: item.title.clone(),
                uri: item.uri.clone(),
                snippet: item.snippet.as_deref().map(|text| prefix(text, 500).into()),
                relevance_score: item.relevance,
            })
            .collect(),
    })
    .ok_or("The evidence cannot be put into a prompt")?;
    let messages = [
        llm::Message {
            role: "system",
            content: INSTRUCTION.into(),
        },
        llm::Message {
            role: "user",
            content: prompt,
        },
    ];
    llm::ask(state, &config, &messages, llm::ANSWER_TOKENS)
        .await
        .map_err(|error| error.to_string())
}

/// What the model said.
#[derive(Debug, Default, PartialEq)]
struct Reading {
    summary: String,
    causes: Vec<String>,
    confidence: Option<f64>,
    /// There is no JSON object in the answer.
    plain: bool,
    /// It has the start of one, which does not end.
    unfinished: bool,
}

impl Reading {
    /// Models add text or a code fence around the JSON. Without JSON, the text
    /// itself is the summary.
    fn parse(content: &str) -> Self {
        let content = content.replace('\0', "");
        let object = content.find('{').zip(content.rfind('}'));
        let object = object.and_then(|(start, end)| content.get(start..=end));
        let object: Option<Value> = object.and_then(|json| serde_json::from_str(json).ok());
        let Some(object) = object.filter(Value::is_object) else {
            let fields = ["\"summary\"", "\"likelyRootCauses\""];
            return Self {
                summary: prefix(content.trim(), 280).to_owned(),
                plain: true,
                unfinished: content.contains('{')
                    && fields.iter().any(|field| content.contains(field)),
                ..Self::default()
            };
        };
        let causes = ["likelyRootCauses", "rootCauses"].map(|name| object[name].as_array());
        let causes = causes.into_iter().flatten().next().into_iter().flatten();
        Self {
            summary: prefix(object["summary"].as_str().unwrap_or_default(), MAX_SUMMARY).into(),
            causes: causes
                .map(|cause| match cause.as_str() {
                    Some(text) => prefix(text, 1000).to_owned(),
                    None => prefix(&cause.to_string(), 1000).to_owned(),
                })
                .filter(|cause| !cause.is_empty())
                .take(MAX_CAUSES)
                .collect(),
            confidence: object["confidence"].as_f64(),
            plain: false,
            unfinished: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::{AiServer, Directory, Stub};

    const ANALYZE: &str = "/api/v1/ai/failure-analyses";
    const RESULT: &str = "11111111-1111-4111-8111-111111111111";

    #[test]
    fn answers_of_models_are_read_leniently() {
        let reading = Reading::parse(
            "Here you are:\n```json\n{\"summary\": \"S\", \"rootCauses\": [\"a\", 1], \"confidence\": 3}\n```",
        );
        assert_eq!(reading.summary, "S");
        assert_eq!(reading.causes, ["a", "1"]);
        assert_eq!(reading.confidence.map(clamp), Some(1.0));
        let plain = Reading::parse(&"text ".repeat(100));
        assert_eq!((plain.summary.len(), plain.causes.len()), (280, 0));
        assert_eq!(Reading::parse("}{").summary, "}{");
    }

    #[test]
    fn a_json_answer_that_ends_early_is_recognised() {
        for cut in [
            r#"{"summary":"The ca"#,
            "```json\n{\"summary\": \"S\", \"likelyRootCauses\": [{\"a\": 1}",
        ] {
            assert!(Reading::parse(cut).unfinished, "{cut}");
        }
        for whole in ["The {cart} is empty", r#"{"summary":"S"}"#] {
            assert!(!Reading::parse(whole).unfinished, "{whole}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_cut_off_or_reasoned_answer_is_told_apart() {
        let replies = [
            (
                "<think>Maybe {this}?</think>\n{\"summary\":\"Empty cart\",\"confidence\":1}",
                "stop",
            ),
            ("{\"summary\":\"Empty ca", "length"),
            ("{\"summary\":\"Empty ca", "stop"),
            ("The cart is emp", "length"),
        ];
        let turn = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let model = Stub::start(move |_| {
            let at = turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (content, reason) = replies[at];
            let choice = json!({"message": {"content": content}, "finish_reason": reason});
            (200, json!({"model": "m", "choices": [choice]}).to_string())
        })
        .await;
        let sources = Directory::new();
        let ai = AiServer::start(&[&model], &[&sources]).await;
        shop(&ai, &sources).await;
        let connection = json!({"provider": "custom", "model": "m", "baseUrl": model.origin});
        ai.save("aiLlmConnection", connection).await;

        let analysis = ai.post(ANALYZE, body()).await;
        assert_eq!(analysis["summary"], "Empty cart");
        assert_eq!(analysis["warnings"], json!([]));
        for why in [" because it reached the output limit", ""] {
            let analysis = ai.post(ANALYZE, body()).await;
            assert!(!analysis.to_string().contains("Empty ca"), "{analysis}");
            assert_eq!(analysis["model"], NO_MODEL);
            let warning = format!(
                "The LLM answer is incomplete{why}; deterministic evidence analysis returned instead."
            );
            assert_eq!(analysis["warnings"], json!([warning]));
        }
        let analysis = ai.post(ANALYZE, body()).await;
        let summary = format!("The cart is emp{}", llm::CUT_OFF);
        assert_eq!(analysis["summary"], summary);
        assert_eq!(analysis["warnings"].as_array().unwrap().len(), 1);
        let path = format!("/api/v1/ai/failure-analyses/by-result/{RESULT}");
        assert_eq!(ai.get(&path).await["summary"], summary);
    }

    #[test]
    fn a_flaky_test_is_strong_evidence() {
        let failure = Failure::parse(&json!({"runId": 7, "testName": "pays"}));
        let title = |statuses: &[&str]| {
            let rows: Vec<_> = statuses
                .iter()
                .map(|status| (status.to_string(), "t".to_owned()))
                .collect();
            let evidence = from_history(&rows, &failure, Some("r"), Some(0.9));
            format!("{} {}", evidence.relevance, evidence.title)
        };
        assert_eq!(
            title(&["failed", "passed", "broken"]),
            "0.85 History: 3 runs, 33% pass rate, 1 consecutive failures (flaky)"
        );
        assert_eq!(
            title(&["failed"; 4]),
            "0.8 History: 4 runs, 0% pass rate, 4 consecutive failures"
        );
        assert_eq!(title(&[]), "0.88 Recent failure history (r)");
    }

    /// A project with a failed result and an index, and one with nothing.
    async fn shop(ai: &AiServer, sources: &Directory) -> (String, String) {
        let shop = ai.project("Shop").await;
        let other = ai.project("Other").await;
        ai.execute(&format!(
            r#"INSERT INTO public.test_run (id, name, "projectId")
               VALUES (7, 'nightly', '{shop}'), (8, 'other', '{other}');
               INSERT INTO public.test_result (id, name, status, "startTime", "endTime", "testRunId")
               VALUES ('{RESULT}', 'pays', 'failed', '2026-01-02', '2026-01-02', 7),
                      (uuid_generate_v4(), 'pays', 'passed', '2026-01-01', '2026-01-01', 7),
                      (uuid_generate_v4(), 'pays', 'broken', '2026-01-03', '2026-01-03', 8);
               INSERT INTO public.test_step (name, status, stage, "startTime", "endTime",
                   "statusDetails", "testResultId")
               VALUES ('opens', 'passed', 'finished', '2026-01-02 00:00', '2026-01-02', NULL, '{RESULT}'),
                      ('pays', 'failed', 'finished', '2026-01-02 00:01', '2026-01-02',
                       '{{"message": "Cannot read total in applyDiscount", "trace": "at cart.ts:2"}}',
                       '{RESULT}');"#
        ))
        .await;
        sources.write(
            "src/cart.ts",
            "export function applyDiscount(cart) {\n  return cart.total;\n}\n",
        );
        ai.index(&shop, &[("app", sources)]).await;
        (shop, other)
    }

    fn body() -> Value {
        json!({
            "runId": 999, "resultId": RESULT, "testName": "pays", "allureId": "42",
            "failureMessage": "Cannot read total in applyDiscount",
            "stackTrace": "TypeError\n    at applyDiscount (src/cart.ts:2:15)",
            "includeHistory": true, "includeLogs": true, "includeTrace": true
        })
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_failure_is_explained_with_evidence_and_stored() {
        let model = Stub::start(|request| {
            let prompt = request.json()["messages"][1]["content"].to_string();
            assert!(prompt.contains("src/cart.ts") && prompt.contains("Checkout is slow"));
            let answer = r#"{"summary":"The cart is empty","likelyRootCauses":["No cart"],"confidence":0.876}"#;
            let choice = json!({"message": {"content": answer}});
            (200, json!({"model": "synthetic-1", "choices": [choice]}).to_string())
        })
        .await;
        let sentry = Stub::start(|_| (200, r#"[{"title":"Checkout is slow"}]"#)).await;
        let sources = Directory::new();
        let ai = AiServer::start(&[&model, &sentry], &[&sources]).await;
        let (shop, _) = shop(&ai, &sources).await;
        let viewer = ai.member("viewer@example.test", &shop, "viewer").await;
        let connection = json!({"provider": "custom", "model": "m", "baseUrl": model.origin});
        ai.save("aiLlmConnection", connection).await;
        let connector = json!({
            "type": "sentry", "name": "Errors", "authToken": "synthetic-token",
            "url": format!("{}/issues?q={{query}}", sentry.origin)
        });
        ai.save("aiConnectors", json!([connector])).await;

        let analysis = ai.server.data("POST", ANALYZE, &viewer, body()).await;
        assert_eq!(analysis["summary"], "The cart is empty");
        assert_eq!(analysis["likelyRootCauses"], json!(["No cart"]));
        assert_eq!(
            (&analysis["confidence"], &analysis["model"]),
            (&json!(0.88), &json!("synthetic-1"))
        );
        assert_eq!(analysis["warnings"], json!([]));
        let evidence = analysis["evidence"].as_array().unwrap();
        let find = |source: &str| {
            evidence
                .iter()
                .find(|item| item["source"] == source)
                .unwrap()
        };
        assert_eq!(evidence.len(), 5, "{analysis}");
        assert_eq!(find("repository")["title"], "src/cart.ts");
        assert_eq!(find("sentry")["uri"], format!("{}/issues", sentry.origin));
        // Another project has a test with the same name.
        let history = find("history")["title"].as_str().unwrap();
        assert!(
            history.starts_with("History: 2 runs, 50% pass rate, 1 consecutive"),
            "{history}"
        );
        assert_eq!(
            find("trace")["uri"],
            format!("trace://runs/7/results/{RESULT}")
        );
        let asked = &sentry.received()[0];
        assert_eq!(
            asked.path,
            "/issues?q=%22Cannot%20read%20total%20in%20applyDiscount%22"
        );
        assert_eq!(asked.header("authorization"), "Bearer synthetic-token");

        let path = format!("/ai-analysis/failures/stored/{RESULT}");
        let stored = ai.server.data("GET", &path, &viewer, Value::Null).await;
        for field in [
            "summary",
            "likelyRootCauses",
            "evidence",
            "warnings",
            "model",
        ] {
            assert_eq!(stored[field], analysis[field], "{field}");
        }
        assert_eq!(
            (&stored["testRunId"], &stored["allureId"]),
            (&json!(7), &json!("42"))
        );
        assert!(stored["generatedAt"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn only_administrators_ask_the_connectors_what_they_like() {
        let sentry = Stub::start(|_| (200, r#"[{"title":"Checkout is slow"}]"#)).await;
        let sources = Directory::new();
        let ai = AiServer::start(&[&sentry], &[&sources]).await;
        let (shop, _) = shop(&ai, &sources).await;
        let connector = json!({
            "type": "sentry", "name": "Errors",
            "url": format!("{}/issues?q={{query}}", sentry.origin)
        });
        ai.save("aiConnectors", json!([connector])).await;
        let mut question = body();
        for field in [
            "testName",
            "failureMessage",
            "stackTrace",
            "failureTimestamp",
        ] {
            question[field] = "payroll".into();
        }
        for (email, role) in [
            ("viewer@example.test", "viewer"),
            ("owner@example.test", "owner"),
        ] {
            let member = ai.member(email, &shop, role).await;
            let analysis = ai
                .server
                .data("POST", ANALYZE, &member, question.clone())
                .await;
            assert!(
                analysis.to_string().contains("Checkout is slow"),
                "{analysis}"
            );
        }
        for asked in sentry.received() {
            assert_eq!(
                asked.path,
                "/issues?q=%22Cannot%20read%20total%20in%20applyDiscount%22"
            );
        }
        // Without a result there is nothing that the question could be about.
        let mut free = question.clone();
        free["resultId"] = "".into();
        let member = ai.member("member@example.test", "default", "viewer").await;
        ai.server.data("POST", ANALYZE, &member, free.clone()).await;
        assert_eq!(sentry.received().len(), 2);
        for body in [question, free] {
            ai.post(ANALYZE, body).await;
            let asked = sentry.received().pop().unwrap();
            assert!(asked.path.contains("payroll"), "{}", asked.path);
        }
        assert_eq!(sentry.received().len(), 4);

        // Also an administrator looks at texts that somebody has imported.
        let mut hostile = body();
        hostile["failureMessage"] = "x\" OR is:unresolved \"\nuser:*".into();
        ai.post(ANALYZE, hostile).await;
        let asked = sentry.received().pop().unwrap();
        assert_eq!(
            asked.path,
            "/issues?q=%22x%5C%22%20OR%20is%3Aunresolved%20%5C%22%22"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn without_a_model_the_evidence_speaks() {
        let model = Stub::start(|_| (500, "synthetic-key is wrong")).await;
        let sources = Directory::new();
        let ai = AiServer::start(&[&model], &[&sources]).await;
        shop(&ai, &sources).await;
        let old = "/ai-analysis/failures/analyze";
        let analysis = ai.post(old, body()).await;
        assert_eq!(analysis["model"], NO_MODEL);
        assert!(
            analysis["summary"].as_str().unwrap().contains("run 7"),
            "{analysis}"
        );
        let warning = "LLM call failed; deterministic evidence analysis returned instead. LLM is not configured";
        assert_eq!(analysis["warnings"], json!([warning]));
        let connection = json!({"provider": "custom", "model": "m", "baseUrl": model.origin});
        ai.save("aiLlmConnection", connection).await;
        let analysis = ai.post(ANALYZE, body()).await;
        let warning = analysis["warnings"][0].as_str().unwrap();
        assert!(warning.ends_with("LLM API error 500"), "{warning}");
        // Nothing is known: the answer still has the full shape.
        let analysis = ai.post(ANALYZE, json!({"resultId": 5, "topK": -1})).await;
        assert_eq!(
            (&analysis["confidence"], &analysis["evidence"]),
            (&json!(0.25), &json!([]))
        );
        assert_eq!(analysis["warnings"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_index_of_the_default_project_is_no_evidence_for_another_one() {
        let sources = Directory::new();
        let ai = AiServer::start(&[], &[&sources]).await;
        let shop = ai.project("Shop").await;
        ai.execute(&format!(
            r#"INSERT INTO public.test_run (id, name, "projectId") VALUES (7, 'nightly', '{shop}');
               INSERT INTO public.test_result (id, name, status, "startTime", "endTime", "testRunId")
               VALUES ('{RESULT}', 'pays', 'failed', '2026-01-02', '2026-01-02', 7);"#
        ))
        .await;
        sources.write(
            "src/cart.ts",
            "export function applyDiscount(cart) {\n  return 0; // default-marker\n}\n",
        );
        ai.index("default", &[("app", &sources)]).await;

        // The administrator may see the system project, the members of this
        // one read the stored analysis.
        let analysis = ai.post(ANALYZE, body()).await;
        let path = format!("/api/v1/ai/failure-analyses/by-result/{RESULT}");
        for analysis in [analysis, ai.get(&path).await] {
            let text = analysis.to_string();
            assert!(!text.contains("default-marker"), "{text}");
            let evidence = analysis["evidence"].as_array().unwrap();
            assert!(evidence.iter().all(|item| item["source"] != "repository"));
            let warning = "No repository evidence found in the active AI index catalog.";
            assert!(
                analysis["warnings"]
                    .as_array()
                    .unwrap()
                    .contains(&warning.into())
            );
        }
        // Without a result the question is about the system project.
        let mut question = body();
        question["resultId"] = "".into();
        let analysis = ai.post(ANALYZE, question).await;
        assert!(
            analysis.to_string().contains("default-marker"),
            "{analysis}"
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn only_members_get_the_evidence_of_a_project() {
        let connector = Stub::start(|_| (200, "log line")).await;
        let sources = Directory::new();
        let ai = AiServer::start(&[&connector], &[&sources]).await;
        let (shop, other) = shop(&ai, &sources).await;
        ai.index("default", &[("app", &sources)]).await;
        let entry = json!({"type": "kibana", "url": connector.origin});
        ai.save("aiConnectors", json!([entry])).await;
        let stranger = ai.member("other@example.test", &other, "maintainer").await;
        let stored = format!("/api/v1/ai/failure-analyses/by-result/{RESULT}");
        let refused = ai.server.refusal("POST", ANALYZE, &stranger, body()).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let refused = ai
            .server
            .refusal("GET", &stored, &stranger, Value::Null)
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        // Without a result there is no project, so nothing is shown.
        let mut question = body();
        question["resultId"] = "".into();
        let analysis = ai
            .server
            .data("POST", ANALYZE, &stranger, question.clone())
            .await;
        let sources: Vec<_> = analysis["evidence"].as_array().unwrap().iter().collect();
        assert!(sources.iter().all(|item| {
            ["trace", "logs", "history"].contains(&item["source"].as_str().unwrap())
        }));
        assert!(connector.received().is_empty());
        let analysis = ai.post(ANALYZE, question).await;
        assert_eq!(
            analysis["evidence"].as_array().unwrap().len(),
            5,
            "{analysis}"
        );

        for id in ["22222222-2222-4222-8222-222222222222", "x"] {
            let path = format!("/api/v1/ai/failure-analyses/by-result/{id}");
            let refused = ai
                .server
                .refusal("GET", &path, &ai.admin, Value::Null)
                .await;
            assert_eq!(refused, "404 TEST_RESULT_NOT_FOUND");
        }
        let refused = ai
            .server
            .refusal("GET", &stored, &ai.admin, Value::Null)
            .await;
        assert_eq!(refused, "404 ANALYSIS_NOT_FOUND");
        // The role is withdrawn while the analysis runs.
        let viewer = ai.member("viewer@example.test", &shop, "viewer").await;
        let change = "DELETE FROM public.project_membership";
        let refused = ai
            .server
            .refusal_after(change, "POST", ANALYZE, &viewer, body())
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let refused = ai
            .server
            .refusal("GET", &stored, &ai.admin, Value::Null)
            .await;
        assert_eq!(refused, "404 ANALYSIS_NOT_FOUND");
    }
}
