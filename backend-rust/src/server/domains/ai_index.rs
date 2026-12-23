//! The source index: jobs, repositories and automatic indexing.

use crate::server::{
    ai::{
        active_project,
        auto_index::{self, Config},
        catalog, jobs, read_setting,
        repositories::Repository,
        still_admin, write_setting,
    },
    auth::{AdminUser, CurrentUser, SessionOnly, confirm_admin, project::DEFAULT_PROJECT_ID},
    domains::ai_webhooks,
    error::HttpError,
    http::{JsonBody, Reply, ok},
    routes::Routes,
    state::ServerState,
};
use axum::{
    extract::{Request, State},
    http::Method,
};
use serde_json::{Map, Value, json};
use std::time::Instant;

pub fn routes() -> Routes {
    const CATALOG: &str = "/api/v1/ai/index-catalog";
    const JOBS: &str = "/api/v1/ai/index-jobs";
    const REPOSITORY_TEST: &str = "/api/v1/ai/repositories/test-connections";
    const CONFIG: &str = "/api/v1/ai/auto-index/config";
    const STATUS: &str = "/api/v1/ai-analysis/auto-index/status";
    const RUN: &str = "/api/v1/ai-analysis/auto-index/jobs";
    Routes::default()
        .get(CATALOG, summary)
        .get(JOBS, list_jobs)
        .post(JOBS, create_job)
        .post(REPOSITORY_TEST, test_repository)
        .get(CONFIG, read_config)
        .put(CONFIG, write_config)
        .post(
            "/api/v1/ai/auto-index/webhook-secrets/regenerations",
            regenerate_secret,
        )
        .get(STATUS, status)
        .post(RUN, run)
        .get("/api/v1/ai/auto-index/status", status)
        .post("/api/v1/ai/auto-index/jobs", run)
        .legacy(Method::GET, "/ai-analysis/index/catalog", CATALOG, summary)
        .legacy(
            Method::POST,
            "/ai-analysis/index/repositories",
            JOBS,
            create_job,
        )
        .legacy(
            Method::POST,
            "/ai-analysis/repositories/test-connection",
            REPOSITORY_TEST,
            test_repository,
        )
}

async fn summary(_: AdminUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    let Some(catalog) = catalog::load(&state, DEFAULT_PROJECT_ID).await? else {
        return Ok(ok(json!({
            "generatedAt": null, "repositoryIds": [], "chunkCount": 0, "files": []
        })));
    };
    Ok(ok(json!({
        "generatedAt": catalog.generated_at,
        "repositoryIds": catalog.repository_ids,
        "chunkCount": catalog.chunk_count(),
        "files": catalog.paths(),
    })))
}

async fn list_jobs(_: AdminUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    Ok(ok(jobs::list(&state).await?))
}

fn repository_ids(body: &Value) -> Vec<String> {
    let ids = body["repositoryIds"].as_array().into_iter().flatten();
    ids.filter_map(Value::as_str).map(str::to_owned).collect()
}

async fn enqueue(
    state: &ServerState,
    admin: &CurrentUser,
    project: Option<&str>,
    body: &Value,
) -> Result<jobs::Job, HttpError> {
    still_admin(state, admin).await?;
    let project = active_project(state, project).await?;
    jobs::enqueue(state, project, repository_ids(body)).await
}

async fn create_job(
    AdminUser(admin): AdminUser,
    State(state): State<ServerState>,
    request: Request,
) -> Result<Reply, HttpError> {
    let body = JsonBody::optional(request, &state).await?;
    let body = body.unwrap_or_default();
    let project = body["projectId"].as_str();
    Ok(ok(enqueue(&state, &admin, project, &body).await?))
}

async fn run(
    AdminUser(admin): AdminUser,
    State(state): State<ServerState>,
    request: Request,
) -> Result<Reply, HttpError> {
    let body = JsonBody::optional(request, &state).await?;
    let job = enqueue(&state, &admin, None, &body.unwrap_or_default()).await?;
    Ok(ok(
        json!({"accepted": true, "job": job, "reason": "Index job accepted."}),
    ))
}

/// Tries to reach a repository. Without credentials, it uses the stored ones of
/// the same address.
async fn test_repository(
    AdminUser(admin): AdminUser,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let text = |names: [&str; 2]| {
        let mut values = names.iter().filter_map(|name| body[*name].as_str());
        let value = values.next().unwrap_or_default().trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let mut entry: Map<String, Value> = body.as_object().cloned().unwrap_or_default();
    let path = text(["localPath", "path"]);
    let url = text(["url", "repositoryUrl"]);
    let (kind, address) = match (path, url) {
        (Some(path), _) => {
            entry.insert("localPath".into(), path.clone().into());
            ("local", path)
        }
        (None, Some(url)) => {
            entry.insert("url".into(), url.clone().into());
            ("network", url)
        }
        (None, None) => {
            return Err(HttpError::bad_request(
                "REPOSITORY_VALIDATION",
                "localPath or url is required",
            ));
        }
    };
    entry.insert("id".into(), "test".into());
    if kind == "local" || !entry.get("sourceType").is_some_and(is_remote_type) {
        entry.insert("sourceType".into(), kind.into());
    }
    still_admin(&state, &admin).await?;
    let Some(repository) = Repository::parse(&entry) else {
        return Err(HttpError::internal("a repository with an address is valid"));
    };
    let checked = repository.check(&state).await?;
    let success = checked.is_ok();
    Ok(ok(if kind == "local" {
        json!({
            "success": success,
            "type": "localPath",
            "normalizedPath": checked.unwrap_or_default(),
            "message": if success {
                "Repository path is readable."
            } else {
                "Repository path does not exist, is not a directory or is not in LOCAL_REPOSITORY_ROOTS."
            },
        })
    } else {
        json!({
            "success": success,
            "type": "url",
            "normalizedUrl": address,
            "message": match checked {
                Ok(commit) => format!("Repository is readable at commit {commit}."),
                Err(reason) => format!("Repository is not readable: {reason}."),
            },
        })
    }))
}

fn is_remote_type(kind: &Value) -> bool {
    ["github", "gitlab", "bitbucket", "azure-devops"].contains(&kind.as_str().unwrap_or_default())
}

async fn read_config(_: AdminUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    let config = auto_index::stored(&state).await?;
    let config = config.unwrap_or_else(|| Config::parse(&Value::Null));
    Ok(ok(config.to_json()))
}

async fn write_config(
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    State(state): State<ServerState>,
    JsonBody(body): JsonBody,
) -> Result<Reply, HttpError> {
    let value = Config::parse(&body).to_json().to_string();
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    confirm_admin(&transaction, &admin).await?;
    write_setting(&transaction, auto_index::CONFIG, &value).await?;
    transaction.commit().await?;
    drop(db);
    auto_index::tick(&state, Instant::now()).await?;
    let runtime = state.ai.auto_index.to_json();
    Ok(ok(json!({"success": true, "runtime": runtime})))
}

async fn regenerate_secret(
    AdminUser(admin): AdminUser,
    _: SessionOnly,
    State(state): State<ServerState>,
    request: Request,
) -> Result<Reply, HttpError> {
    let body = JsonBody::optional(request, &state).await?;
    let body = body.unwrap_or_default();
    let provider = body["provider"].as_str().unwrap_or("generic");
    let secret = ai_webhooks::new_secret(&state, &admin, provider).await?;
    Ok(ok(json!({"provider": provider, "secret": secret})))
}

async fn status(_: AdminUser, State(state): State<ServerState>) -> Result<Reply, HttpError> {
    let config = auto_index::stored(&state).await?;
    let mut commits = match read_setting(&state, "lastIndexedCommits").await? {
        Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        None => Value::Null,
    };
    if !commits.is_object() {
        commits = json!({});
    }
    if let Some(summary) = catalog::summary(&**state.db().await?, DEFAULT_PROJECT_ID).await? {
        for (id, revision) in summary.revisions {
            commits[id] = revision.commit.into();
        }
    }
    let jobs = jobs::list(&state).await?;
    let count = |status| jobs.iter().filter(|job| job.status == status).count();
    let mut queue = json!({
        "enqueued": count(jobs::Status::Queued),
        "running": count(jobs::Status::Running),
        "latestJob": jobs.first(),
    });
    if jobs.is_empty() {
        queue["note"] = "No indexing jobs have been triggered yet.".into();
    }
    Ok(ok(json!({
        "config": config.map(|config| config.to_json()),
        "lastIndexedCommits": commits,
        "queueStatus": queue,
        "watchStatus": state.ai.auto_index.to_json(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::{
        search::{self, Query},
        testing::{AiServer, Directory},
    };
    use std::time::Duration;

    const JOBS: &str = "/api/v1/ai/index-jobs";
    const CATALOG: &str = "/api/v1/ai/index-catalog";

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn repositories_are_indexed_for_a_project() {
        let (app, lib) = (Directory::new(), Directory::new());
        app.write("src/cart.ts", "export function applyDiscount() {}\n");
        app.write("node_modules/x.js", "ignored");
        lib.write("src/money.ts", "export class Money {}\n");
        let ai = AiServer::start(&[], &[&app, &lib]).await;
        assert_eq!(ai.get(CATALOG).await["generatedAt"], Value::Null);
        let job = ai.post(JOBS, Value::Null).await;
        assert_eq!(
            (&job["status"], &job["projectId"]),
            (&json!("queued"), &json!("default"))
        );
        let job = ai.finished(job["id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "failed");
        assert!(
            job["message"]
                .as_str()
                .unwrap()
                .contains("aiAnalysisRepositories")
        );

        let both = [("app", &app), ("lib", &lib)];
        let job = ai.index("default", &both).await;
        assert_eq!(
            (&job["status"], &job["catalogChunks"]),
            (&json!("completed"), &json!(2))
        );
        assert_eq!(
            job["progress"],
            json!({"current": 2, "phase": "completed", "total": 2})
        );
        let catalog = ai.get("/ai-analysis/index/catalog").await;
        assert_eq!(catalog["files"], json!(["src/cart.ts", "src/money.ts"]));
        assert_eq!(catalog["repositoryIds"], json!(["app", "lib"]));
        // Bun and the sidecar can read the same index.
        for (kind, key) in [
            ("full", "aiAnalysisIndexCatalogFull:default"),
            ("summary", "aiAnalysisIndexCatalog:default"),
        ] {
            let raw = ai.stored(key).await;
            assert!(crate::index_catalog::validate_catalog(kind, &raw).is_ok());
        }

        // One repository is read again, the other one keeps its files, also
        // when its directory is gone.
        app.write("src/order.ts", "export const order = 1;\n");
        lib.write("src/rate.ts", "export const rate = 1;\n");
        let job = ai.post(JOBS, json!({"repositoryIds": ["app"]})).await;
        ai.finished(job["id"].as_str().unwrap()).await;
        let files = json!(["src/cart.ts", "src/money.ts", "src/order.ts"]);
        assert_eq!(ai.get(CATALOG).await["files"], files);
        drop(lib);
        let job = ai.post("/api/v1/ai/auto-index/jobs", Value::Null).await;
        assert_eq!(job["accepted"], true);
        let job = ai.finished(job["job"]["id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "completed");
        assert!(
            job["message"]
                .as_str()
                .unwrap()
                .starts_with("Repository lib: "),
            "{job}"
        );
        assert_eq!(ai.get(CATALOG).await["files"], files);

        // A project of its own has an index of its own.
        let shop = ai.project("Shop").await;
        app.write("src/shop.ts", "export const shop = 1;\n");
        let job = ai.index(&shop, &[("app", &app)]).await;
        assert_eq!(job["catalogChunks"], 3);
        assert_eq!(ai.get(CATALOG).await["files"], files);
        let body = json!({"projectId": "missing"});
        let refused = ai.server.refusal("POST", JOBS, &ai.admin, body).await;
        assert_eq!(refused, "404 PROJECT_NOT_FOUND");
        let user = ai
            .member("user@example.test", "default", "maintainer")
            .await;
        for (method, path) in [("GET", CATALOG), ("GET", JOBS), ("POST", JOBS)] {
            let refused = ai.server.refusal(method, path, &user, Value::Null).await;
            assert_eq!(refused, "403 ADMIN_REQUIRED");
        }
        let change = r#"UPDATE public."user" SET role = 'user'"#;
        let refused = ai
            .server
            .refusal_after(change, "POST", JOBS, &ai.admin, json!({}));
        assert_eq!(refused.await, "403 ADMIN_REQUIRED");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn ignored_files_and_files_with_secrets_are_not_indexed() {
        let app = Directory::new();
        for (path, content) in [
            (
                ".gitignore",
                "secrets.json\nconfig/local.yml\n.env.yml\n/generated/\n*.tmp.ts\n!keep.tmp.ts\n",
            ),
            ("secrets.json", "{\"key\": \"synthetic\"}"),
            ("config/local.yml", "password: synthetic"),
            ("config/app.yml", "port: 1"),
            (".env.yml", "KEY: synthetic"),
            ("generated/a.ts", "generated"),
            ("src/generated/b.ts", "kept"),
            ("src/a.tmp.ts", "ignored"),
            ("src/keep.tmp.ts", "kept"),
            ("web/.gitignore", "local.ts\n"),
            ("web/local.ts", "ignored"),
            ("src/local.ts", "kept"),
            // Not in any .gitignore.
            ("deploy/credentials.json", "{\"key\": \"synthetic\"}"),
            ("deploy/.env.production.json", "{\"key\": \"synthetic\"}"),
            ("deploy/secrets/db.yaml", "password: synthetic"),
            ("src/secrets.ts", "export function readSecret() {}"),
        ] {
            app.write(path, content);
        }
        let ai = AiServer::start(&[], &[&app]).await;
        let job = ai.index("default", &[("app", &app)]).await;
        assert_eq!(job["status"], "completed", "{job}");
        assert_eq!(
            ai.get(CATALOG).await["files"],
            json!([
                "config/app.yml",
                "src/generated/b.ts",
                "src/keep.tmp.ts",
                "src/local.ts",
                "src/secrets.ts",
            ])
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn what_is_gone_or_excluded_is_not_found_before_the_next_job() {
        for engine in ["", "legacy"] {
            let (app, lib) = (Directory::new(), Directory::new());
            app.write("src/a.ts", "export const sharedMarker = 1;\n");
            app.write("src/deleted.ts", "export const sharedMarker = 2;\n");
            app.write("old/b.ts", "export const sharedMarker = 3;\n");
            app.write("src/ignored.ts", "export const sharedMarker = 4;\n");
            lib.write("src/lib.ts", "export const sharedMarker = 5;\n");
            let environment = [("VERIQORN_AI_SEARCH_ENGINE", engine)];
            let ai = AiServer::start_with(&[], &[&app, &lib], &environment).await;
            let both = [("app", &app), ("lib", &lib)];
            assert_eq!(ai.index("default", &both).await["catalogChunks"], 5);

            let found = async || {
                let query = Query {
                    text: "sharedMarker".into(),
                    ..Query::default()
                };
                let found = search::search(&ai.server.state, "default", query).await;
                let items = found.unwrap().items.into_iter();
                let mut paths: Vec<_> = items.map(|item| item.path).collect();
                paths.sort();
                let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "list_indexed_files", "arguments": {}}});
                let list = ai.post("/api/v1/mcp/messages", list).await;
                let list = list["result"]["content"][0]["text"].as_str().unwrap();
                let listed: Vec<_> = list.lines().skip(1).collect();
                assert_eq!(listed, paths, "{engine}");
                paths
            };
            assert_eq!(found().await.len(), 5);
            std::fs::remove_file(app.path().join("src/deleted.ts")).unwrap();
            app.write(".gitignore", "ignored.ts\n");
            assert_eq!(
                found().await,
                ["old/b.ts", "src/a.ts", "src/lib.ts"],
                "{engine}"
            );

            let entry = |id: &str, directory: &Directory| json!({"id": id, "localPath": directory.path(), "excludeDirs": ["old"]});
            let entries = json!([entry("app", &app), entry("lib", &lib)]);
            ai.save("aiAnalysisRepositories", entries).await;
            assert_eq!(found().await, ["src/a.ts", "src/lib.ts"], "{engine}");
            ai.save("aiAnalysisRepositories", json!([entry("app", &app)]))
                .await;
            assert_eq!(found().await, ["src/a.ts"], "{engine}");
            assert_eq!(ai.get(CATALOG).await["repositoryIds"], json!(["app"]));
            ai.save("aiAnalysisRepositories", json!([])).await;
            assert!(found().await.is_empty(), "{engine}");
        }
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_sources_of_the_platform_are_not_those_of_another_project() {
        let app = Directory::new();
        app.write("test/own.spec.ts", "const platformMarker = 'own';\n");
        let ai = AiServer::start(&[], &[&app]).await;
        let shop = ai.project("Shop").await;
        // What Bun stored by itself for a project without repositories, and the
        // index that it built from them.
        let built_in = json!([{"id": "test-suite", "localPath": "test", "sourceType": "local"}]);
        let repositories = format!("aiAnalysisRepositories?projectId={shop}");
        ai.save(&repositories, built_in.clone()).await;
        ai.save("aiAnalysisRepositories", built_in).await;
        let index = json!({
            "generatedAt": "2026-01-02T03:04:05.000Z", "repositoryIds": ["test-suite"],
            "chunks": [{
                "filePath": "test/platform.spec.ts", "content": "const platformMarker = 1;",
                "chunkIndex": 0, "repositoryId": "test-suite", "tokens": ["platformmarker"]
            }]
        })
        .to_string();
        let key = format!("aiAnalysisIndexCatalogFull:{shop}");
        ai.execute(&format!(
            "INSERT INTO public.settings (key, value)
             VALUES ('{key}', '{index}'), ('aiAnalysisIndexCatalogFull:default', '{index}')"
        ))
        .await;
        let search = async |project: &str| {
            let query = Query {
                text: "platformMarker".into(),
                ..Query::default()
            };
            let found = search::search(&ai.server.state, project, query).await;
            found.unwrap().items.len()
        };

        // The system project may mean the platform itself. But this server does not
        // have those sources, so nobody knows which of them are still there.
        let paths = async |project: &str| {
            let index = catalog::load(&ai.server.state, project).await.unwrap();
            index.map_or(0, |index| index.paths().len())
        };
        assert_eq!((paths("default").await, paths(&shop).await), (1, 0));
        assert_eq!((search("default").await, search(&shop).await), (0, 0));
        let inventory = format!("/api/v1/projects/{shop}/test-coverage/inventory-jobs");
        let refused = ai
            .server
            .refusal("POST", &inventory, &ai.admin, Value::Null)
            .await;
        assert_eq!(refused, "409 COVERAGE_NO_INDEX");
        let job = ai.post(JOBS, json!({"projectId": shop})).await;
        let job = ai.finished(job["id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "failed", "{job}");
        // Nothing is deleted.
        assert_eq!(ai.stored(&key).await, index);
        assert!(
            ai.stored(&format!("aiAnalysisRepositories:{shop}"))
                .await
                .contains("test-suite")
        );

        // A repository of the project with the same name is its own.
        let job = ai.index(&shop, &[("test-suite", &app)]).await;
        assert_eq!(job["status"], "completed", "{job}");
        assert_eq!(search(&shop).await, 1);
        let built = ai.post(&inventory, Value::Null).await;
        assert_eq!(built["indexedTestFiles"], 1);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn the_index_of_the_system_project_stays_there_when_the_default_moves() {
        let app = Directory::new();
        app.write("test/own.spec.ts", "const systemMarker = 'default';\n");
        let ai = AiServer::start(&[], &[&app]).await;
        // Repositories and an index from before projects existed.
        ai.save(
            "aiAnalysisRepositories",
            json!([{"id": "app", "localPath": app.path()}]),
        )
        .await;
        let index = json!({
            "generatedAt": "2026-01-02T03:04:05.000Z", "repositoryIds": ["app"],
            "chunks": [{
                "filePath": "test/own.spec.ts", "content": "const systemMarker = 'default';",
                "chunkIndex": 0, "repositoryId": "app", "tokens": ["systemmarker"]
            }]
        });
        ai.execute(&format!(
            "INSERT INTO public.settings (key, value) VALUES ('aiAnalysisIndexCatalogFull', '{}')",
            index.to_string().replace('\'', "''")
        ))
        .await;
        let shop = ai.project("Shop").await;
        let path = format!("/api/v1/projects/{shop}");
        let default = json!({"isDefault": true});
        ai.server.data("PATCH", &path, &ai.admin, default).await;

        let search = async |project: &str| {
            let query = Query {
                text: "systemMarker".into(),
                ..Query::default()
            };
            let found = search::search(&ai.server.state, project, query).await;
            found.unwrap().items.len()
        };
        let inventory = async |project: &str| {
            let path = format!("/api/v1/projects/{project}/test-coverage/inventory-jobs");
            let (_, reply) = ai.server.call("POST", &path, &ai.admin, Value::Null).await;
            reply["data"]["indexedTestFiles"].clone()
        };
        assert_eq!((search(&shop).await, search("default").await), (0, 1));
        // The shop has no index, so it gets no inventory.
        assert_eq!(inventory(&shop).await, Value::Null);
        assert_eq!(inventory("default").await, 1);
        assert_eq!(ai.get(CATALOG).await["repositoryIds"], json!(["app"]));
        let job = ai.post(JOBS, json!({"projectId": shop})).await;
        let job = ai.finished(job["id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "failed", "{job}");

        for body in [json!({"projectId": "default"}), Value::Null] {
            let job = ai.post(JOBS, body).await;
            assert_eq!(job["projectId"], "default");
            let job = ai.finished(job["id"].as_str().unwrap()).await;
            assert_eq!(job["status"], "completed", "{job}");
        }
        assert_eq!((search(&shop).await, search("default").await), (0, 1));
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn repositories_are_tested_before_they_are_saved() {
        const PATH: &str = "/api/v1/ai/repositories/test-connections";
        let directory = Directory::new();
        directory.write("src/a.ts", "a");
        let ai = AiServer::start(&[], &[&directory]).await;
        let path = directory.path().join("src");
        let report = ai.post(PATH, json!({"path": path})).await;
        assert_eq!(
            (&report["success"], &report["type"]),
            (&json!(true), &json!("localPath"))
        );
        assert!(report["normalizedPath"].as_str().unwrap().ends_with("src"));
        let outside = directory.path().parent().unwrap();
        let report = ai.post(PATH, json!({"localPath": outside})).await;
        assert_eq!(
            (&report["success"], &report["normalizedPath"]),
            (&json!(false), &json!(""))
        );
        for (url, reason) in [
            (
                "https://git.example.test/a",
                "Outbound host is not allowlisted",
            ),
            ("http://git.example.test/a", "HTTPS"),
        ] {
            let report = ai.post(PATH, json!({"url": url})).await;
            assert_eq!(
                (&report["success"], &report["normalizedUrl"]),
                (&json!(false), &json!(url))
            );
            assert!(
                report["message"].as_str().unwrap().contains(reason),
                "{report}"
            );
        }
        let refused = ai.server.refusal("POST", PATH, &ai.admin, json!({})).await;
        assert_eq!(refused, "400 REPOSITORY_VALIDATION");
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn a_changed_source_starts_a_job() {
        const CONFIG: &str = "/api/v1/ai/auto-index/config";
        const STATUS: &str = "/api/v1/ai/auto-index/status";
        let app = Directory::new();
        app.write("src/a.ts", "export const a = 1;");
        let ai = AiServer::start(&[], &[&app]).await;
        let status = ai.get(STATUS).await;
        assert_eq!(
            (&status["config"], &status["watchStatus"]["active"]),
            (&json!(null), &json!(false))
        );
        ai.index("default", &[("app", &app)]).await;
        assert_eq!(ai.get(CONFIG).await["enabled"], false);
        let config = json!({
            "enabled": true, "mode": "poll", "pollIntervalMinutes": 10, "watchIntervalMinutes": 2
        });
        let saved = ai.server.data("PUT", CONFIG, &ai.admin, config).await;
        let runtime = &saved["runtime"];
        assert_eq!(
            (&runtime["active"], &runtime["watchedRepositories"]),
            (&json!(true), &json!(1))
        );

        let state = &ai.server.state;
        let start = Instant::now();
        let tick = async |minutes: u64| {
            let now = start + Duration::from_secs(minutes * 60);
            auto_index::tick(state, now).await.unwrap();
            ai.get(JOBS).await.as_array().unwrap().len()
        };
        assert_eq!(tick(3).await, 1);
        app.write("src/b.ts", "export const b = 1;");
        assert_eq!(tick(4).await, 1);
        assert_eq!(tick(6).await, 2);
        let status = ai.get("/api/v1/ai-analysis/auto-index/status").await;
        let job = status["queueStatus"]["latestJob"]["id"].as_str().unwrap();
        assert_eq!(status["watchStatus"]["lastRunJobId"], job);
        assert_eq!(ai.finished(job).await["catalogChunks"], 2);
        // The next poll counts from the last job. The database has its own clock.
        assert_eq!(tick(14).await, 2);
        ai.execute(
            r#"UPDATE public.index_job SET "createdAt" = "createdAt" - interval '11 minutes'"#,
        )
        .await;
        assert_eq!(tick(17).await, 3);
        let config = json!({"enabled": false});
        let saved = ai.server.data("PUT", CONFIG, &ai.admin, config).await;
        assert_eq!(saved["runtime"]["active"], false);
        assert_eq!(tick(60).await, 3);
    }
}
