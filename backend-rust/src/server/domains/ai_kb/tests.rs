//! The routes and the jobs against a real PostgreSQL and a model that the test
//! drives by hand.

use super::jobs::run_next;
use crate::server::{
    ai::{
        catalog::{self, Catalog, SourceFile},
        testing::{AiServer, Directory},
    },
    state::ServerState,
    testing::{FakeCall, FakeLlm, TestServer, next_event},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::task::JoinHandle;

const SETTLE: Duration = Duration::from_millis(300);

fn kb(project: &str, path: &str) -> String {
    format!("/api/v1/projects/{project}/kb/{path}")
}

async fn create(server: &TestServer, admin: &str, name: &str) -> String {
    let body = json!({"name": name});
    let project = server.data("POST", "/api/v1/projects", admin, body).await;
    project["id"].as_str().unwrap().to_owned()
}

async fn member(
    server: &TestServer,
    admin: &str,
    email: &str,
    project: &str,
    role: &str,
) -> String {
    let (id, token) = server.user(admin, email).await;
    let path = format!("/api/v1/projects/{project}/members");
    let body = json!({"userId": id, "projectRole": role});
    server.data("POST", &path, admin, body).await;
    token
}

async fn index(state: &ServerState, project: &str, files: &[(&str, &str)]) {
    let catalog = Catalog {
        generated_at: String::new(),
        repository_ids: vec!["app".into()],
        files: files
            .iter()
            .map(|(path, content)| SourceFile {
                repository: "app".into(),
                path: (*path).into(),
                content: (*content).into(),
            })
            .collect(),
    };
    // An index counts only with its repository.
    let repositories = json!([{"id": "app", "url": "https://git.example.test/app"}]);
    let sql = "INSERT INTO public.settings (key, value) VALUES ($1, $2)
               ON CONFLICT (key) DO NOTHING";
    let key = format!("aiAnalysisRepositories:{project}");
    let db = state.db().await.unwrap();
    db.execute(sql, &[&key, &repositories.to_string()])
        .await
        .unwrap();
    let revisions = BTreeMap::new();
    catalog::publish(state, project, catalog, revisions, None)
        .await
        .unwrap();
}

async fn execute(server: &TestServer, sql: &str) {
    server.database.db().await.batch_execute(sql).await.unwrap();
}

async fn count(server: &TestServer, sql: &str) -> i64 {
    let db = server.database.db().await;
    db.query_one(sql, &[]).await.unwrap().get(0)
}

/// Makes the lease of every running job run out.
async fn let_leases_run_out(server: &TestServer) {
    execute(
        server,
        r#"UPDATE public.kb_generation_job SET "updatedAt" = now() - interval '1 hour'"#,
    )
    .await;
}

fn run(server: &TestServer) -> JoinHandle<bool> {
    let state = server.state.clone();
    tokio::spawn(async move { run_next(&state).await.unwrap() })
}

/// An article that the server accepts from the model.
fn article(title: &str, mark: &str) -> Value {
    let text = format!(
        "## Purpose\n\n{}",
        format!("{mark} describes a behavior. ").repeat(20)
    );
    let content = json!({"title": title, "contentMarkdown": text}).to_string();
    json!({"model": "synthetic-1", "choices": [{"message": {"content": content}}]})
}

fn prompt(call: &FakeCall) -> String {
    call.body["messages"][1]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Answers `calls` requests of one job and returns their prompts.
async fn answer(model: &FakeLlm, calls: usize, mark: &str) -> Vec<String> {
    let mut prompts = Vec::new();
    for number in 0..calls {
        let call = model.accept().await;
        prompts.push(prompt(&call));
        call.reply(200, article(&format!("{mark} {number}"), mark))
            .await;
    }
    prompts
}

/// No path of this index belongs to a topic, so a job asks for the overview only.
const PLAIN: &[(&str, &str)] = &[("notes/alpha.md", "Alpha text.")];

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_generated_knowledge_base_is_read_by_the_members() {
    let model = FakeLlm::start().await;
    let (server, admin) = model.serve().await;
    let shop = create(&server, &admin, "Shop").await;
    let other = create(&server, &admin, "Other").await;
    let viewer = member(&server, &admin, "viewer@example.test", &shop, "viewer").await;
    let writer = member(&server, &admin, "writer@example.test", &shop, "maintainer").await;
    let neighbour = member(&server, &admin, "other@example.test", &other, "owner").await;
    index(
        &server.state,
        &shop,
        &[(
            "src/notification/send.ts",
            "// SHOP-ONLY sends a mail when an order is paid, and retries it once after a failure.\n",
        )],
    )
    .await;
    let limit = "/api/v1/settings/aiKbGenerationPrompt";
    let value = json!({"value": "Write for shop owners."});
    server.data("POST", limit, &admin, value).await;

    let empty = server
        .data("GET", &kb(&shop, "status"), &viewer, Value::Null)
        .await;
    assert_eq!(empty["articleCount"], 0);
    assert!(empty["status"].is_null() && empty["isGenerating"] == false);

    let jobs = kb(&shop, "generation-jobs");
    let refused = server.refusal("POST", &jobs, &viewer, Value::Null).await;
    assert_eq!(refused, "403 PROJECT_FORBIDDEN");
    let started = server.data("POST", &jobs, &writer, Value::Null).await;
    assert_eq!(started["status"], "running");
    let again = server.data("POST", &jobs, &writer, Value::Null).await;
    assert_eq!(again["jobId"], started["jobId"]);
    assert_eq!(
        again["message"],
        "KB generation is already running for this project."
    );

    let job = run(&server);
    // First the model puts the parts of the project together into topics.
    let call = model.accept().await;
    assert!(
        prompt(&call).contains("- Send (1): Send"),
        "{}",
        prompt(&call)
    );
    let topics = json!({"topics": [{"title": "Notifications and Reruns", "category": "Operations",
        "description": "Mail about orders.", "parts": ["Send"]}]});
    let content = topics.to_string();
    call.reply(
        200,
        json!({"model": "synthetic-1", "choices": [{"message": {"content": content}}]}),
    )
    .await;
    let prompts = answer(&model, 2, "Orders").await;
    assert!(prompts[0].contains("Domains visible in the evidence: Notifications and Reruns."));
    assert!(prompts[1].contains("SHOP-ONLY") && prompts[1].contains("Write for shop owners."));
    assert!(job.await.unwrap());

    let status = server
        .data("GET", &kb(&shop, "status"), &viewer, Value::Null)
        .await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["jobId"], started["jobId"]);
    assert_eq!(status["articleCount"], 2);
    assert_eq!(status["message"], "Generated 2 KB articles.");
    assert_eq!(status["progress"]["current"], 2);
    assert!(status["finishedAt"].as_str().unwrap().ends_with('Z'));
    assert!(status["indexVersion"].as_str().unwrap().ends_with('Z'));

    let listed = server
        .data("GET", &kb(&shop, "articles"), &viewer, Value::Null)
        .await;
    assert_eq!(listed[0]["slug"], "index-overview");
    assert_eq!(listed[1]["slug"], "notifications-and-reruns");
    assert_eq!(listed[1]["order"], 1);
    assert_eq!(listed[1]["title"], "Orders 1");
    assert_eq!(listed[1]["metadata"]["generationMode"], "llm");
    assert_eq!(listed[1]["metadata"]["model"], "synthetic");
    assert_eq!(listed[1]["generatedAt"], status["lastGeneratedAt"]);
    // No source text leaves with an article.
    assert!(!listed.to_string().contains("SHOP-ONLY"), "{listed}");

    let filtered = kb(&shop, "articles?category=Operations");
    let filtered = server.data("GET", &filtered, &viewer, Value::Null).await;
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    let categories = server
        .data("GET", &kb(&shop, "categories"), &viewer, Value::Null)
        .await;
    assert_eq!(
        categories,
        json!([{"category": "Operations", "count": 1}, {"category": "Overview", "count": 1}])
    );
    // Bun stored source excerpts with its articles.
    execute(
        &server,
        r#"UPDATE public.kb_article SET metadata = metadata || '{"evidenceBrief": ["SHOP-ONLY"]}'"#,
    )
    .await;
    let one = kb(&shop, "articles/notifications-and-reruns");
    let shown = server.data("GET", &one, &viewer, Value::Null).await;
    assert!(!shown.to_string().contains("evidenceBrief"), "{shown}");
    let missing = kb(&shop, "articles/nothing");
    let refused = server.refusal("GET", &missing, &viewer, Value::Null).await;
    assert_eq!(refused, "404 ARTICLE_NOT_FOUND");

    // Nothing of the project is visible from another one.
    for path in [
        "articles",
        "articles/index-overview",
        "categories",
        "status",
    ] {
        let path = kb(&shop, path);
        let refused = server.refusal("GET", &path, &neighbour, Value::Null).await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{path}");
    }
    let listed = server
        .data("GET", &kb(&other, "articles"), &neighbour, Value::Null)
        .await;
    assert_eq!(listed, json!([]));
    let own = kb(&other, "articles/index-overview");
    let refused = server.refusal("GET", &own, &neighbour, Value::Null).await;
    assert_eq!(refused, "404 ARTICLE_NOT_FOUND");
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_job_of_a_stopped_server_is_taken_again_and_published_once() {
    let model = FakeLlm::start().await;
    let (server, admin) = model.serve().await;
    let shop = create(&server, &admin, "Shop").await;
    index(&server.state, &shop, PLAIN).await;
    let jobs = kb(&shop, "generation-jobs");
    let started = server.data("POST", &jobs, &admin, Value::Null).await;

    // The server stops while the model works.
    let first = run(&server);
    let _unanswered = model.accept().await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());

    // The job is not lost and nobody runs it a second time while it may live.
    let status = server
        .data("GET", &kb(&shop, "status"), &admin, Value::Null)
        .await;
    assert_eq!(status["status"], "running");
    assert!(!run_next(&server.state).await.unwrap());
    let again = server.data("POST", &jobs, &admin, Value::Null).await;
    assert_eq!(again["jobId"], started["jobId"]);

    // Two servers find the abandoned job at once. One of them runs it.
    let_leases_run_out(&server).await;
    let (one, two) = (run(&server), run(&server));
    answer(&model, 1, "Restarted").await;
    let ran = (one.await.unwrap(), two.await.unwrap());
    assert!(ran == (true, false) || ran == (false, true), "{ran:?}");
    assert!(!run_next(&server.state).await.unwrap());

    let status = server
        .data("GET", &kb(&shop, "status"), &admin, Value::Null)
        .await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["articleCount"], 1);
    assert_eq!(status["jobId"], started["jobId"]);
    let attempts = "SELECT attempts::bigint FROM public.kb_generation_job";
    assert_eq!(count(&server, attempts).await, 2);
    // The model was asked no more often.
    let extra = tokio::time::timeout(SETTLE, model.accept()).await;
    assert!(extra.is_err());
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_worker_that_lost_its_job_changes_nothing() {
    let model = FakeLlm::start().await;
    let (server, admin) = model.serve().await;
    let shop = create(&server, &admin, "Shop").await;
    index(&server.state, &shop, PLAIN).await;
    let jobs = kb(&shop, "generation-jobs");
    server.data("POST", &jobs, &admin, Value::Null).await;

    let stalled = run(&server);
    let late = model.accept().await;
    let_leases_run_out(&server).await;
    let next = run(&server);
    let current = model.accept().await;

    // The first worker gets its answer only now, and may not publish it.
    late.reply(200, article("Stale", "Stale")).await;
    assert!(stalled.await.unwrap());
    let articles = "SELECT count(*) FROM public.kb_article";
    assert_eq!(count(&server, articles).await, 0);
    let running = "SELECT count(*) FROM public.kb_generation_job WHERE status = 'running'";
    assert_eq!(count(&server, running).await, 1);

    current.reply(200, article("Fresh", "Fresh")).await;
    assert!(next.await.unwrap());
    let listed = server
        .data("GET", &kb(&shop, "articles"), &admin, Value::Null)
        .await;
    assert_eq!(listed[0]["title"], "Fresh");
    assert_eq!(count(&server, articles).await, 1);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_job_ends_when_it_cannot_succeed() {
    let model = FakeLlm::start().await;
    let (server, admin) = model.serve().await;
    let shop = create(&server, &admin, "Shop").await;
    index(&server.state, &shop, PLAIN).await;
    let jobs = kb(&shop, "generation-jobs");
    let status = async || {
        server
            .data("GET", &kb(&shop, "status"), &admin, Value::Null)
            .await
    };

    // A job that stops its server again and again is given up.
    server.data("POST", &jobs, &admin, Value::Null).await;
    execute(
        &server,
        "UPDATE public.kb_generation_job SET status = 'running', attempts = 3",
    )
    .await;
    let_leases_run_out(&server).await;
    assert!(run_next(&server.state).await.unwrap());
    let ended = status().await;
    assert_eq!(ended["status"], "failed");
    assert_eq!(
        ended["message"],
        "KB generation was interrupted before completion."
    );
    assert_eq!(ended["isGenerating"], false);

    // A model that fails leaves the fixed text and says so.
    let started = server.data("POST", &jobs, &admin, Value::Null).await;
    assert_eq!(started["message"], "KB generation started.");
    let job = run(&server);
    let call = model.accept().await;
    call.reply(500, json!({"error": "synthetic-key refused"}))
        .await;
    assert!(job.await.unwrap());
    let ended = status().await;
    assert_eq!(ended["status"], "done");
    let message = ended["message"].as_str().unwrap();
    assert!(message.contains("LLM API error 500"), "{message}");
    assert!(!message.contains("synthetic-key"), "{message}");
    let listed = server
        .data("GET", &kb(&shop, "articles"), &admin, Value::Null)
        .await;
    assert_eq!(
        listed[0]["metadata"]["generationMode"],
        "deterministic-fallback"
    );

    // An archived project gets no new articles.
    server.data("POST", &jobs, &admin, Value::Null).await;
    let job = run(&server);
    let call = model.accept().await;
    execute(
        &server,
        &format!(r#"UPDATE public.project SET "isArchived" = true WHERE id = '{shop}'"#),
    )
    .await;
    call.reply(200, article("Late", "Late")).await;
    assert!(job.await.unwrap());
    let ended = "SELECT count(*) FROM public.kb_generation_job
        WHERE status = 'failed' AND message = 'Project is archived'";
    assert_eq!(count(&server, ended).await, 1);
    let late = "SELECT count(*) FROM public.kb_article WHERE title = 'Late'";
    assert_eq!(count(&server, late).await, 0);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_project_without_an_index_is_read_from_its_own_repositories_only() {
    let sources = Directory::new();
    sources.write("chat/room.ts", "export const room = 'DEFAULT-ONLY';\n");
    let ai = AiServer::start(&[], &[&sources]).await;
    let server = &ai.server;
    let admin = &ai.admin;
    let shop = create(server, admin, "Shop").await;
    let empty = create(server, admin, "Empty").await;
    let repositories = json!([{"id": "app", "localPath": sources.path()}]);
    ai.save(
        &format!("aiAnalysisRepositories?projectId={shop}"),
        repositories,
    )
    .await;
    // What Bun stored by itself for a project without repositories.
    let built_in = json!([{"id": "test-suite", "localPath": "test", "sourceType": "local"}]);
    ai.save(
        &format!("aiAnalysisRepositories?projectId={empty}"),
        built_in,
    )
    .await;
    index(
        &server.state,
        "default",
        &[("secret/chat.ts", "// DEFAULT-ONLY")],
    )
    .await;

    for project in [&shop, &empty] {
        ai.post(&kb(project, "generation-jobs"), Value::Null).await;
        assert!(run_next(&server.state).await.unwrap());
    }

    // Without a model the articles have the fixed text.
    let status = ai.get(&kb(&shop, "status")).await;
    assert_eq!(status["status"], "done", "{status}");
    let listed = ai.get(&kb(&shop, "articles")).await;
    assert_eq!(listed[1]["slug"], "room");
    assert_eq!(listed[1]["metadata"]["generationMode"], "deterministic");
    let files = &listed[1]["metadata"]["evidenceFiles"];
    assert_eq!(files[0]["filePath"], "chat/room.ts");
    assert!(!listed.to_string().contains("secret/chat.ts"));

    let status = ai.get(&kb(&empty, "status")).await;
    assert_eq!(status["status"], "failed", "{status}");
    let message = status["message"].as_str().unwrap();
    assert!(message.starts_with("No indexed source files"), "{message}");
    assert!(!message.contains("test-suite"), "{message}");
    assert_eq!(ai.get(&kb(&empty, "articles")).await, json!([]));
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_withdrawn_role_starts_no_job() {
    let server = TestServer::start().await;
    let admin = server.admin().await;
    let shop = create(&server, &admin, "Shop").await;
    let writer = member(&server, &admin, "writer@example.test", &shop, "maintainer").await;
    let demote = "UPDATE public.project_membership SET \"projectRole\" = 'viewer'";
    let jobs = kb(&shop, "generation-jobs");
    let refused = server
        .refusal_after(demote, "POST", &jobs, &writer, Value::Null)
        .await;
    assert_eq!(refused, "403 PROJECT_FORBIDDEN");
    let rows = "SELECT count(*) FROM public.kb_generation_job";
    assert_eq!(count(&server, rows).await, 0);
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_job_that_bun_left_is_shown_as_ended() {
    let server = TestServer::start().await;
    let admin = server.admin().await;
    let shop = create(&server, &admin, "Shop").await;
    let job = json!({
        "jobId": "00000000-0000-0000-0000-000000000001", "projectId": shop, "status": "running",
        "startedAt": "2026-01-02T03:04:05.000Z", "updatedAt": "2026-01-02T03:05:00.000Z",
        "progress": {"current": 1, "total": 3, "currentTopic": "t"}
    });
    execute(
        &server,
        &format!(
            "INSERT INTO public.settings (key, value) VALUES ('aiKbGenerationJob:{shop}', '{job}')"
        ),
    )
    .await;
    let status = server
        .data("GET", &kb(&shop, "status"), &admin, Value::Null)
        .await;
    assert_eq!(status["status"], "failed");
    assert_eq!(status["isGenerating"], false);
    assert_eq!(status["finishedAt"], "2026-01-02T03:05:00.000Z");
    assert_eq!(status["progress"]["total"], 3);
}

fn event(data: Option<String>) -> Value {
    let data = data.expect("the stream ended");
    serde_json::from_str(data.strip_prefix("data: ").unwrap()).unwrap()
}

#[tokio::test]
#[ignore = "needs PostgreSQL, see server/testing.rs"]
async fn a_question_is_answered_from_the_articles_of_its_project() {
    let model = FakeLlm::start().await;
    let (server, admin) = model.serve().await;
    let shop = create(&server, &admin, "Shop").await;
    let other = create(&server, &admin, "Other").await;
    let viewer = member(&server, &admin, "kb-chat@example.test", &shop, "viewer").await;
    let conversation = server
        .data("POST", "/api/v1/chat/conversations", &viewer, Value::Null)
        .await;
    let conversation = format!("/api/v1/chat/conversations/{}", conversation["id"]);
    let chat = format!("{conversation}/message-streams");
    let question =
        |project: &str| json!({"content": "How are cards charged?", "projectId": project});

    let empty = server
        .refusal("POST", &chat, &viewer, question(&shop))
        .await;
    assert_eq!(empty, "409 KB_EMPTY");
    for (project, slug, content) in [
        (&shop, "overview", "A shop."),
        (&shop, "payments", "Cards are charged once."),
        (&other, "secrets", "OTHER-PROJECT-ONLY cards charged"),
    ] {
        let sql = format!(
            r#"INSERT INTO public.kb_article ("projectId", slug, title, category, content, "indexVersion")
               VALUES ('{project}', '{slug}', '{slug}', 'general', '{content}', 'v1')"#
        );
        execute(&server, &sql).await;
    }
    // The project of somebody else stays closed.
    let closed = server
        .refusal("POST", &chat, &viewer, question(&other))
        .await;
    assert_eq!(closed, "403 PROJECT_FORBIDDEN");
    // A refused question is not stored.
    let messages = format!("{conversation}/messages");
    let stored = server.data("GET", &messages, &viewer, Value::Null).await;
    assert_eq!(stored, json!([]));

    let response = server.send("POST", &chat, &viewer, question(&shop)).await;
    assert_eq!(response.status(), 200);
    let mut events = response.into_body();
    let mut call = model.accept().await;
    let system = prompt_of(&call, 0);
    assert!(system.contains("Cards are charged once."), "{system}");
    assert!(system.find("=== payments ===") < system.find("=== overview ==="));
    assert!(!system.contains("OTHER-PROJECT-ONLY"), "{system}");
    assert_eq!(prompt_of(&call, 1), "How are cards charged?");

    call.start_events().await;
    call.piece("Once.").await;
    let first = event(next_event(&mut events).await);
    assert_eq!(first, json!({"type": "chunk", "content": "Once."}));
    call.done().await;
    let done = event(next_event(&mut events).await);
    assert_eq!(done["type"], "done");
    assert_eq!(done["message"]["content"], "Once.");
    assert_eq!(next_event(&mut events).await, None);
}

fn prompt_of(call: &FakeCall, message: usize) -> String {
    let content = &call.body["messages"][message]["content"];
    content.as_str().unwrap().to_owned()
}
