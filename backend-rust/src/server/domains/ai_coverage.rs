//! Test coverage of a project: an inventory of units with the evidence for
//! each, and the scores, gaps and recommendations computed from it.

mod units;

use crate::{
    coverage_reads::{
        InventoryRebuildInput, InventoryRebuildUnit, aggregate_inventory, compute_breakdown,
        compute_gaps, compute_inventory, compute_module_aggregates, recent_results,
    },
    server::{
        ai::{catalog, read_setting, to_fixed, write_setting},
        auth::{
            ProjectMaintainer, ProjectViewer,
            project::{self, ProjectRole},
        },
        error::HttpError,
        http::{Reply, ok},
        routes::Routes,
        state::ServerState,
        timestamps::now,
    },
};
use axum::{extract::State, http::StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

const INVENTORY: &str = "testCoverageInventory";
const RECOMMENDATIONS: &str = "testCoverageRecommendations";
/// Which evidence counts: for one project, or for all without a setting of
/// their own.
const EVIDENCE: &str = "coverageEvidenceConfig";
/// What the calculations accept. They refuse a larger inventory.
const MAX_INVENTORY: usize = 4 * 1024 * 1024;
const MAX_RECOMMENDATIONS: usize = 12;

pub fn routes() -> Routes {
    Routes::default()
        .get(
            "/api/v1/projects/{projectId}/test-coverage/summary",
            summary,
        )
        .get(
            "/api/v1/projects/{projectId}/test-coverage/inventory",
            show_inventory,
        )
        .post(
            "/api/v1/projects/{projectId}/test-coverage/inventory-jobs",
            rebuild,
        )
        .get(
            "/api/v1/projects/{projectId}/test-coverage/modules",
            modules,
        )
        .get(
            "/api/v1/projects/{projectId}/test-coverage/breakdown",
            breakdown,
        )
        .get("/api/v1/projects/{projectId}/test-coverage/gaps", gaps)
        .get(
            "/api/v1/projects/{projectId}/test-coverage/recommendations",
            show_recommendations,
        )
        .post(
            "/api/v1/projects/{projectId}/test-coverage/recommendation-jobs",
            recommend,
        )
        .get("/api/v1/ai-analysis/coverage/{projectId}/summary", summary)
        .post(
            "/api/v1/ai-analysis/coverage/{projectId}/recommendation-jobs",
            recommend,
        )
}

/// The stored inventory, or `None` before the first inventory job.
async fn inventory(state: &ServerState, project: &str) -> Result<Option<String>, HttpError> {
    let raw = read_setting(state, &format!("{INVENTORY}:{project}")).await?;
    if raw.as_ref().is_some_and(|raw| raw.len() > MAX_INVENTORY) {
        return Err(HttpError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "COVERAGE_INVENTORY_TOO_LARGE",
            "The coverage inventory of this project is too large",
        ));
    }
    Ok(raw)
}

async fn summary(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let raw = inventory(&state, &access.project_id).await?;
    // An inventory that cannot be read counts as none.
    let aggregate = raw.and_then(|raw| aggregate_inventory(&raw));
    let (mut score, mut confidence, mut total, mut covered) = (0.0, 0.0, 0, 0);
    if let Some(aggregate) = aggregate {
        total = aggregate.total_units;
        covered = aggregate.covered_units;
        if aggregate.risk_weight_sum > 0.0 {
            let average = |sum: f64| sum / aggregate.risk_weight_sum;
            score = to_fixed(100.0 * average(aggregate.weighted_coverage_sum), 1);
            confidence = to_fixed(average(aggregate.confidence_weighted_sum), 2);
        }
    }
    Ok(ok(json!({
        "projectCoverageScore": score.clamp(0.0, 100.0),
        "totalUnits": total,
        "coveredUnits": covered,
        "projectConfidence": confidence,
        "confidenceBand": match confidence {
            0.75.. => "high",
            0.5.. => "medium",
            _ => "low",
        },
        "generatedAt": now(),
    })))
}

async fn show_inventory(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let project = &access.project_id;
    let raw = inventory(&state, project).await?;
    let stored = raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let empty = || json!({"projectId": project, "totalUnits": 0, "units": [], "generatedAt": null});
    Ok(ok(stored
        .filter(|stored| stored["units"].is_array())
        .unwrap_or_else(empty)))
}

/// Builds the inventory: the units from the indexed sources of the project, the
/// evidence from the results of the last runs and from its indexed tests. The
/// index of another project, also of the default one, is not used: every member
/// sees what is stored here.
async fn rebuild(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
) -> Result<Reply, HttpError> {
    let project = &access.project_id;
    let (with_results, with_sources) = evidence_wanted(&state, project).await?;
    let catalog = catalog::present(&state, project).await?.ok_or_else(|| {
        HttpError::conflict(
            "COVERAGE_NO_INDEX",
            "Index a repository of this project first: the inventory is built from its sources",
        )
    })?;
    let scan = tokio::task::spawn_blocking(move || {
        let units = units::units(&catalog.files);
        let indexed = if with_sources {
            units::indexed_tests(&catalog.files, &units)
        } else {
            units::Indexed {
                files: 0,
                units: Vec::new(),
            }
        };
        (units, indexed)
    });
    let (found, indexed) = scan.await.map_err(HttpError::internal)?;
    let results = if with_results {
        let db = state.db().await?;
        recent_results(&**db, project).await?
    } else {
        Vec::new()
    };
    let input = InventoryRebuildInput {
        project_id: project.clone(),
        include_imported_run_results: with_results,
        indexed_test_files: indexed.files,
        indexed_test_unit_ids: indexed.units,
        generated_at: now(),
        units: found
            .into_iter()
            .map(|unit| InventoryRebuildUnit {
                unit_id: unit.id,
                unit_type: unit.kind.into(),
                module_key: unit.module,
                display_name: unit.name,
                is_critical: unit.critical,
                test_keywords: unit.keywords,
            })
            .collect(),
    };
    let built = tokio::task::spawn_blocking(move || compute_inventory(&input, &results));
    let built = built.await.map_err(HttpError::internal)?;
    store(&state, &access, INVENTORY, &built).await?;
    Ok(ok(built))
}

/// Whether imported results and indexed test sources count. Both do, unless the
/// setting says `false`.
async fn evidence_wanted(state: &ServerState, project: &str) -> Result<(bool, bool), HttpError> {
    let mut raw = read_setting(state, &format!("{EVIDENCE}:{project}")).await?;
    if raw.is_none() {
        raw = read_setting(state, EVIDENCE).await?;
    }
    let config: Value = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    Ok((
        config["includeImportedRunResults"] != false,
        config["includeIndexedTestSources"] != false,
    ))
}

/// Writes a result of this domain, if the user may still change the project.
async fn store(
    state: &ServerState,
    access: &ProjectMaintainer,
    name: &str,
    value: &Value,
) -> Result<(), HttpError> {
    let project = &access.project_id;
    let mut db = state.db().await?;
    let transaction = db.transaction().await?;
    let role = ProjectRole::Maintainer;
    project::confirm_active(&transaction, &access.user, project, role).await?;
    let key = format!("{name}:{project}");
    write_setting(&transaction, &key, &value.to_string()).await?;
    transaction.commit().await?;
    Ok(())
}

async fn modules(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let raw = inventory(&state, &access.project_id).await?;
    let groups = raw.and_then(|raw| compute_module_aggregates(&raw));
    let modules: Vec<Value> = groups
        .unwrap_or_default()
        .into_iter()
        .map(|group| {
            let number = |name: &str| group[name].as_f64().unwrap_or_default();
            let weight = number("weightSum");
            let score = if weight > 0.0 {
                to_fixed(100.0 * number("coverageSum") / weight, 1)
            } else {
                0.0
            };
            json!({
                "moduleKey": group["moduleKey"],
                "coverageScore": score,
                "unitCount": group["total"],
                "coveredUnits": group["covered"],
                "averageConfidence": to_fixed(number("confidenceSum") / number("total").max(1.0), 2),
            })
        })
        .collect();
    Ok(ok(modules))
}

fn round(value: &mut Value, names: &[&str]) {
    for name in names {
        if let Some(number) = value[*name].as_f64() {
            value[*name] = to_fixed(number, 3).into();
        }
    }
}

async fn breakdown(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let raw = inventory(&state, &access.project_id).await?;
    let mut units = raw
        .and_then(|raw| compute_breakdown(&raw))
        .unwrap_or_default();
    for unit in &mut units {
        round(unit, &["effectiveCoverage", "riskWeight", "unitConfidence"]);
    }
    Ok(ok(units))
}

/// The gaps of an inventory, the most important first.
fn sorted_gaps(raw: &str) -> Vec<Value> {
    let mut gaps = compute_gaps(raw).unwrap_or_default();
    for gap in &mut gaps {
        round(gap, &["effectiveCoverage", "riskWeight"]);
    }
    order_gaps(&mut gaps);
    gaps
}

fn order_gaps(gaps: &mut [Value]) {
    let order = |gap: &Value| {
        let priorities = ["critical", "high", "medium", "low"];
        let priority = priorities.iter().position(|name| gap["priority"] == *name);
        let coverage = gap["effectiveCoverage"].as_f64().unwrap_or_default();
        (priority, coverage)
    };
    gaps.sort_by(|a, b| {
        let ((a, a_coverage), (b, b_coverage)) = (order(a), order(b));
        a.cmp(&b).then(a_coverage.total_cmp(&b_coverage))
    });
}

async fn gaps(State(state): State<ServerState>, access: ProjectViewer) -> Result<Reply, HttpError> {
    let raw = inventory(&state, &access.project_id).await?;
    Ok(ok(raw.map(|raw| sorted_gaps(&raw)).unwrap_or_default()))
}

async fn show_recommendations(
    State(state): State<ServerState>,
    access: ProjectViewer,
) -> Result<Reply, HttpError> {
    let key = format!("{RECOMMENDATIONS}:{}", access.project_id);
    let raw = read_setting(&state, &key).await?;
    let stored = raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let items = stored.and_then(|stored| stored["items"].as_array().cloned());
    Ok(ok(items.unwrap_or_default()))
}

async fn recommend(
    State(state): State<ServerState>,
    access: ProjectMaintainer,
) -> Result<Reply, HttpError> {
    let project = &access.project_id;
    let raw = inventory(&state, project).await?;
    let gaps = raw.map(|raw| sorted_gaps(&raw)).unwrap_or_default();
    let created = now();
    let items = recommendations(gaps, Utc::now().timestamp_millis(), &created);
    let value = json!({"projectId": project, "generatedAt": created, "items": items});
    store(&state, &access, RECOMMENDATIONS, &value).await?;
    Ok(ok(items))
}

/// Says what to do about the most important gaps.
fn recommendations(gaps: Vec<Value>, milliseconds: i64, created: &str) -> Vec<Value> {
    let stamp = base36(milliseconds.unsigned_abs());
    gaps.into_iter()
        .take(MAX_RECOMMENDATIONS)
        .zip(0..)
        .map(|(gap, index)| {
            let name = gap["displayName"].as_str().unwrap_or_default();
            let reason = gap["reason"].as_str().unwrap_or_default();
            let (title, action, habit) = if reason.contains("no imported execution evidence") {
                (
                    format!("Run and import evidence for \"{name}\""),
                    "Run the existing test in CI and import its result into Veriqorn.",
                    "Keep the scenario in the regression suite to establish execution freshness and stability.",
                )
            } else {
                let untested = gap["effectiveCoverage"] == 0.0;
                (
                    format!("Add tests for \"{name}\""),
                    if untested {
                        "Create a baseline happy-path test case."
                    } else {
                        "Add scenarios for error handling and edge cases."
                    },
                    "Include the unit in the regression suite to raise execution freshness.",
                )
            };
            json!({
                "id": format!("rec_{stamp}_{}", base36(index)),
                "unitId": gap["unitId"],
                "displayName": name,
                "moduleKey": gap["moduleKey"],
                "priority": gap["priority"],
                "title": title,
                "rationale": reason,
                "suggestedActions": [
                    action,
                    habit,
                    "Wire assertions beyond status codes — validate body shapes and side effects.",
                ],
                "createdAt": created,
            })
        })
        .collect()
}

fn base36(mut number: u64) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((number % 36) as u32, 36).unwrap_or('0'));
        number /= 36;
        if number == 0 {
            return digits.into_iter().rev().collect();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::{AiServer, Directory};

    fn unit(id: &str, critical: bool, code: f64, test: f64) -> Value {
        json!({
            "unitId": id, "displayName": id, "moduleKey": "cart", "unitType": "function",
            "isCritical": critical, "evidence": {
                "codePresence": code, "testPresence": test, "indexedTestPresence": test,
                "executionFreshness": 0.0, "executionStability": 0.0, "assertionDepth": 0.0,
                "incidentLink": 0.0
            }
        })
    }

    #[test]
    fn the_most_important_gaps_come_first() {
        let gap = |name: &str, priority: &str, coverage: f64, reason: &str| {
            json!({
                "displayName": name, "priority": priority, "effectiveCoverage": coverage,
                "reason": reason, "unitId": name, "moduleKey": "m"
            })
        };
        let gaps = vec![
            gap("a", "low", 0.4, "x"),
            gap("b", "high", 0.2, "x"),
            gap("c", "high", 0.0, "x"),
            gap(
                "d",
                "critical",
                0.1,
                "Test source found, but no imported execution evidence",
            ),
        ];
        let mut gaps = gaps;
        order_gaps(&mut gaps);
        let items = recommendations(gaps, 1_700_000_000_000, "now");
        let titles: Vec<_> = items
            .iter()
            .map(|item| item["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            [
                "Run and import evidence for \"d\"",
                "Add tests for \"c\"",
                "Add tests for \"b\"",
                "Add tests for \"a\""
            ]
        );
        assert_eq!(items[1]["id"], "rec_loyw3v28_1");
        assert_ne!(
            items[1]["suggestedActions"][0],
            items[2]["suggestedActions"][0]
        );
        assert_eq!(
            recommendations(vec![gap("a", "low", 0.4, "x"); 20], 0, "").len(),
            12
        );
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn coverage_follows_the_stored_inventory() {
        let ai = AiServer::start(&[], &[]).await;
        let shop = ai.project("Shop").await;
        let viewer = ai.member("viewer@example.test", &shop, "viewer").await;
        let summary = format!("/api/v1/projects/{shop}/test-coverage/summary");
        let recommend = format!("/api/v1/projects/{shop}/test-coverage/recommendation-jobs");
        let empty = ai.server.data("GET", &summary, &viewer, Value::Null).await;
        assert_eq!(
            (&empty["totalUnits"], &empty["projectCoverageScore"]),
            (&json!(0), &json!(0.0))
        );
        assert_eq!(ai.post(&recommend, Value::Null).await, json!([]));

        let units = json!([unit("pay", true, 1.0, 0.0), unit("show", false, 1.0, 1.0)]);
        let raw = json!({"units": units}).to_string();
        ai.execute(&format!(
            "INSERT INTO public.settings (key, value) VALUES ('{INVENTORY}:{shop}', '{raw}')"
        ))
        .await;
        let shown = ai.server.data("GET", &summary, &viewer, Value::Null).await;
        assert_eq!(shown["totalUnits"], 2);
        assert!(
            shown["projectCoverageScore"].as_f64().unwrap() > 0.0,
            "{shown}"
        );
        let old = format!("/api/v1/ai-analysis/coverage/{shop}/recommendation-jobs");
        let items = ai.post(&old, Value::Null).await;
        assert_eq!(items[0]["unitId"], "pay");
        let stored = ai.stored(&format!("{RECOMMENDATIONS}:{shop}")).await;
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap()["items"],
            items
        );

        let refused = ai
            .server
            .refusal("POST", &recommend, &viewer, Value::Null)
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        let (_, stranger) = ai.server.user(&ai.admin, "stranger@example.test").await;
        let refused = ai
            .server
            .refusal("GET", &summary, &stranger, Value::Null)
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        ai.execute(&format!(
            "UPDATE public.settings SET value = repeat('x', {MAX_INVENTORY} + 1) WHERE key LIKE '{INVENTORY}%'"
        ))
        .await;
        let refused = ai
            .server
            .refusal("GET", &summary, &viewer, Value::Null)
            .await;
        assert_eq!(refused, "413 COVERAGE_INVENTORY_TOO_LARGE");
    }

    /// Results of every status, in the project and in another one.
    async fn imported(ai: &AiServer, project: &str, other: &str) {
        ai.execute(&format!(
            r#"INSERT INTO public.test_run (id, name, "projectId", "startTime")
               VALUES (1, 'own', '{project}', '2026-01-02'), (2, 'other', '{other}', '2026-01-03'),
                      (3, 'without a project', NULL, '2026-01-01');
               INSERT INTO public.test_result (name, status, "startTime", "endTime", "testRunId")
               SELECT name, status::public.test_result_status_enum, now(), now(), run
               FROM (VALUES ('Dispatch on completion', 'passed', 1), ('dispatch again', 'failed', 1),
                            ('jwt is checked', 'broken', 1), ('cookie is set', 'skipped', 1),
                            ('manual upload of another project', 'passed', 2),
                            ('logout without a project', 'passed', 3)) AS rows (name, status, run)"#
        ))
        .await;
    }

    fn find<'a>(items: &'a Value, unit: &str) -> &'a Value {
        let mut items = items.as_array().unwrap().iter();
        items.find(|item| item["unitId"] == unit).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn an_inventory_is_built_from_the_evidence_of_its_project_only() {
        let own = Directory::new();
        own.write("test/pay.spec.ts", "post('/api/v1/auth/session')");
        own.write(
            "src/server.ts",
            "app.post('/api/v1/auth/session', open)\napp.delete('/api/v1/auth/session', end)\n\
             app.get('/api/v1/projects/:projectId/runs', list)",
        );
        own.write("src/dispatch/send.ts", "export const send = 1");
        own.write("src/dispatch/retry.ts", "export const retry = 1");
        let foreign = Directory::new();
        foreign.write("test/rerun.spec.ts", "it('rerun of the dashboard')");
        let ai = AiServer::start(&[], &[&own, &foreign]).await;
        let shop = ai.project("Shop").await;
        let other = ai.project("Other").await;
        imported(&ai, &shop, &other).await;
        ai.execute(
            "INSERT INTO public.test_result (name, status, \"startTime\", \"endTime\", \"testRunId\")
             VALUES ('list runs', 'passed', now(), now(), 1), ('List runs again', 'failed', now(), now(), 1)",
        )
        .await;
        ai.index("default", &[("app", &foreign)]).await;
        let base = format!("/api/v1/projects/{shop}/test-coverage");
        let rebuild = format!("{base}/inventory-jobs");
        let maintainer = ai
            .member("maintainer@example.test", &shop, "maintainer")
            .await;
        let viewer = ai.member("viewer@example.test", &shop, "viewer").await;
        let stranger = ai.member("stranger@example.test", &other, "owner").await;
        let read = async |name: &str| {
            let path = format!("{base}/{name}");
            ai.server.data("GET", &path, &viewer, Value::Null).await
        };
        let empty = json!({"projectId": shop, "totalUnits": 0, "units": [], "generatedAt": null});
        assert_eq!(read("inventory").await, empty);
        for name in ["modules", "breakdown", "gaps", "recommendations"] {
            assert_eq!(read(name).await, json!([]), "{name}");
        }

        // Only the system project is indexed: its sources are not those of this one.
        let refused = ai
            .server
            .refusal("POST", &rebuild, &maintainer, Value::Null)
            .await;
        assert_eq!(refused, "409 COVERAGE_NO_INDEX");

        ai.index(&shop, &[("app", &own)]).await;
        let built = ai
            .server
            .data("POST", &rebuild, &maintainer, Value::Null)
            .await;
        assert_eq!(built["indexedTestFiles"], 1);
        assert_eq!(built["totalUnits"], 4, "{built}");
        let evidence = |built: &Value, unit: &str| find(&built["units"], unit)["evidence"].clone();
        let session = evidence(&built, "POST:/api/v1/auth/session");
        assert_eq!(
            (&session["indexedTestPresence"], &session["testPresence"]),
            (&json!(1.0), &json!(0.7))
        );
        let runs = evidence(&built, "GET:/api/v1/projects/:projectId/runs");
        assert_eq!(
            (&runs["testPresence"], &runs["indexedTestPresence"]),
            (&json!(1.0), &json!(0.0))
        );
        // Its two imported results are named after it.
        let dispatch = evidence(&built, "part:dispatch");
        assert_eq!(
            (&dispatch["testPresence"], &dispatch["executionStability"]),
            (&json!(1.0), &json!(0.4))
        );
        assert_eq!(read("inventory").await, built);

        let modules = read("modules").await;
        let auth = modules.as_array().unwrap().iter();
        let auth = auth.clone().find(|module| module["moduleKey"] == "auth");
        assert_eq!(auth.unwrap()["unitCount"], 2, "{modules}");
        let breakdown = read("breakdown").await;
        assert_eq!(breakdown.as_array().unwrap().len(), 4);
        let gaps = read("gaps").await;
        let session = find(&gaps, "POST:/api/v1/auth/session");
        assert_eq!(
            session["reason"],
            "Test source found, but no imported execution evidence; Marked as critical"
        );
        let old = format!("/api/v1/ai-analysis/coverage/{shop}/recommendation-jobs");
        let items = ai.post(&old, Value::Null).await;
        assert_eq!(
            items.as_array().unwrap().len(),
            gaps.as_array().unwrap().len()
        );
        assert_eq!(items[0]["unitId"], gaps[0]["unitId"]);
        assert_eq!(read("recommendations").await, items);

        // Both kinds of evidence can be turned off for one project.
        let setting = format!("coverageEvidenceConfig?projectId={shop}");
        let off = json!({"includeImportedRunResults": false, "includeIndexedTestSources": false});
        ai.save(&setting, off).await;
        let built = ai
            .server
            .data("POST", &rebuild, &maintainer, Value::Null)
            .await;
        assert_eq!(built["indexedTestFiles"], 0);
        let units = built["units"].as_array().unwrap();
        assert!(
            units
                .iter()
                .all(|unit| unit["evidence"]["testPresence"] == 0.0)
        );

        for name in [
            "inventory",
            "modules",
            "breakdown",
            "gaps",
            "recommendations",
        ] {
            let path = format!("{base}/{name}");
            let refused = ai
                .server
                .refusal("GET", &path, &stranger, Value::Null)
                .await;
            assert_eq!(refused, "403 PROJECT_FORBIDDEN", "{name}");
        }
        for token in [&viewer, &stranger] {
            let refused = ai
                .server
                .refusal("POST", &rebuild, token, Value::Null)
                .await;
            assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        }
        // The role is withdrawn while the inventory is built.
        let before = ai.stored(&format!("{INVENTORY}:{shop}")).await;
        let change = "DELETE FROM public.project_membership";
        let refused = ai
            .server
            .refusal_after(change, "POST", &rebuild, &maintainer, Value::Null)
            .await;
        assert_eq!(refused, "403 PROJECT_FORBIDDEN");
        assert_eq!(ai.stored(&format!("{INVENTORY}:{shop}")).await, before);
    }

    #[tokio::test]
    #[ignore = "needs PostgreSQL, see server/testing.rs"]
    async fn runs_without_a_project_belong_to_the_default_one() {
        let ai = AiServer::start(&[], &[]).await;
        let other = ai.project("Other").await;
        imported(&ai, &other, &other).await;
        let db = ai.server.database.db().await;
        let results = recent_results(&**db, "default").await.unwrap();
        assert_eq!(
            results,
            [("logout without a project".to_owned(), "passed".to_owned())]
        );
        let results = recent_results(&**db, &other).await.unwrap();
        let mut statuses: Vec<_> = results.iter().map(|(_, status)| status.as_str()).collect();
        statuses.sort_unstable();
        assert_eq!(
            statuses,
            ["broken", "failed", "passed", "passed", "skipped"]
        );
    }
}
