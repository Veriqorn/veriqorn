use crate::{ApiError, AppState, require_internal_token};
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, PartialEq)]
pub(super) struct CoverageAggregate {
    pub weighted_coverage_sum: f64,
    pub risk_weight_sum: f64,
    pub confidence_weighted_sum: f64,
    pub total_units: usize,
    pub covered_units: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InventoryRebuildInput {
    project_id: String,
    include_imported_run_results: bool,
    indexed_test_files: u64,
    indexed_test_unit_ids: Vec<String>,
    generated_at: String,
    units: Vec<InventoryRebuildUnit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InventoryRebuildUnit {
    unit_id: String,
    unit_type: String,
    module_key: String,
    display_name: String,
    is_critical: bool,
    test_keywords: Vec<String>,
}

fn valid_iso_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 24
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.'
        && bytes[23] == b'Z'
        && bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 23) || byte.is_ascii_digit()
        })
}

fn valid_inventory_rebuild_input(input: &InventoryRebuildInput, project_id: &str) -> bool {
    if input.project_id != project_id
        || input.indexed_test_files > 1_000_000
        || input.units.is_empty()
        || input.units.len() > 1_000
        || input.indexed_test_unit_ids.len() > input.units.len()
        || !valid_iso_timestamp(&input.generated_at)
    {
        return false;
    }

    let mut unit_ids = HashSet::with_capacity(input.units.len());
    for unit in &input.units {
        if unit.unit_id.is_empty()
            || unit.unit_id.len() > 512
            || unit.display_name.is_empty()
            || unit.display_name.len() > 512
            || unit.module_key.is_empty()
            || unit.module_key.len() > 128
            || !matches!(
                unit.unit_type.as_str(),
                "api_endpoint" | "domain_operation" | "ui_flow"
            )
            || !unit_ids.insert(unit.unit_id.as_str())
            || unit.test_keywords.len() > 128
            || unit.test_keywords.iter().any(|keyword| keyword.len() > 256)
        {
            return false;
        }
    }

    let mut indexed_ids = HashSet::with_capacity(input.indexed_test_unit_ids.len());
    input
        .indexed_test_unit_ids
        .iter()
        .all(|unit_id| unit_ids.contains(unit_id.as_str()) && indexed_ids.insert(unit_id.as_str()))
}

fn compute_inventory(input: &InventoryRebuildInput, test_results: &[(String, String)]) -> Value {
    let indexed_unit_ids: HashSet<&str> = input
        .indexed_test_unit_ids
        .iter()
        .map(String::as_str)
        .collect();
    let lowered_results: Vec<(String, &str)> = if input.include_imported_run_results {
        test_results
            .iter()
            .map(|(name, status)| (name.to_lowercase(), status.as_str()))
            .collect()
    } else {
        Vec::new()
    };

    let units: Vec<Value> = input
        .units
        .iter()
        .map(|unit| {
            let statuses: Vec<&str> = lowered_results
                .iter()
                .filter(|(name, _)| unit.test_keywords.iter().any(|keyword| name.contains(keyword)))
                .map(|(_, status)| *status)
                .collect();
            let test_present = !statuses.is_empty();
            let pass_count = statuses.iter().filter(|&&status| status == "passed").count();
            let stable = test_present && pass_count as f64 / statuses.len() as f64 > 0.7;
            let fresh = test_present;
            let indexed = indexed_unit_ids.contains(unit.unit_id.as_str());
            json!({
                "unitId": unit.unit_id,
                "unitType": unit.unit_type,
                "moduleKey": unit.module_key,
                "displayName": unit.display_name,
                "isCritical": unit.is_critical,
                "evidence": {
                    "codePresence": 1.0,
                    "indexedTestPresence": if indexed { 1.0 } else { 0.0 },
                    "testPresence": if test_present { 1.0 } else if indexed { 0.7 } else { 0.0 },
                    "executionFreshness": if fresh { 0.8 } else { 0.0 },
                    "executionStability": if stable { 0.9 } else if test_present || indexed { 0.4 } else { 0.0 },
                    "assertionDepth": if test_present { 0.5 } else if indexed { 0.4 } else { 0.0 },
                    "incidentLink": 0.0,
                }
            })
        })
        .collect();

    json!({
        "projectId": input.project_id,
        "indexedTestFiles": input.indexed_test_files,
        "totalUnits": units.len(),
        "units": units,
        "generatedAt": input.generated_at,
    })
}

fn contains_negative_zero(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let (mut i, mut quoted, mut escaped) = (0, false, false);
    while i < bytes.len() {
        let c = bytes[i];
        if quoted {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                quoted = false;
            }
            i += 1;
        } else if c == b'"' {
            quoted = true;
            i += 1;
        } else if c == b'-' || c.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && matches!(bytes[i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            {
                i += 1;
            }
            if raw[start..i]
                .parse::<f64>()
                .is_ok_and(|n| n == 0.0 && n.is_sign_negative())
            {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

pub(super) fn aggregate_inventory(raw: &str) -> Option<CoverageAggregate> {
    if raw.len() > 4 * 1024 * 1024 {
        return None;
    }
    if contains_negative_zero(raw) {
        return None;
    }
    let inventory: Value = serde_json::from_str(raw).ok()?;
    let units = inventory.get("units")?.as_array()?;
    if units.len() > 100_000 {
        return None;
    }
    let mut result = CoverageAggregate {
        weighted_coverage_sum: 0.0,
        risk_weight_sum: 0.0,
        confidence_weighted_sum: 0.0,
        total_units: units.len(),
        covered_units: 0,
    };
    for unit in units {
        let critical = unit.get("isCritical")?.as_bool()?;
        let evidence = unit.get("evidence")?;
        let number = |name: &str| -> Option<f64> {
            let n = evidence.get(name)?.as_f64()?;
            (n.is_finite() && (0.0..=1.0).contains(&n) && !(n == 0.0 && n.is_sign_negative()))
                .then_some(n)
        };
        let code = number("codePresence")?;
        let test = number("testPresence")?;
        let fresh = number("executionFreshness")?;
        let stability = number("executionStability")?;
        let assertion = number("assertionDepth")?;
        let incident = number("incidentLink")?;
        let effective =
            (0.25 * code + 0.3 * test + 0.2 * fresh + 0.15 * stability + 0.1 * assertion)
                .clamp(0.0, 1.0);
        let risk = (0.2
            + 0.35 * if critical { 0.9 } else { 0.4 }
            + 0.25 * 0.3
            + 0.25 * incident
            + 0.15 * if critical { 0.7 } else { 0.3 })
        .clamp(0.2, 1.5);
        let count = [code, test, fresh, stability, assertion]
            .iter()
            .filter(|&&n| n > 0.0)
            .count() as f64;
        let confidence =
            (0.45 * (count / 5.0) + 0.35 * if test > 0.0 { 0.7 } else { 0.3 } + 0.2 * fresh)
                .clamp(0.0, 1.0);
        result.weighted_coverage_sum += effective * risk;
        result.risk_weight_sum += risk;
        result.confidence_weighted_sum += confidence * risk;
        if effective > 0.3 {
            result.covered_units += 1;
        }
    }
    Some(result)
}

pub(super) fn compute_breakdown(raw: &str) -> Option<Vec<Value>> {
    if raw.len() > 4 * 1024 * 1024 || contains_negative_zero(raw) {
        return None;
    }
    let inventory: Value = serde_json::from_str(raw).ok()?;
    let units = inventory.get("units")?.as_array()?;
    if units.len() > 100_000 {
        return None;
    }
    let mut breakdown = Vec::with_capacity(units.len());
    for unit in units {
        let unit_id = unit.get("unitId")?.as_str()?;
        let display_name = unit.get("displayName")?.as_str()?;
        let module_key = unit.get("moduleKey")?.as_str()?;
        let critical = unit.get("isCritical")?.as_bool()?;
        let evidence = unit.get("evidence")?;
        let number = |name: &str| -> Option<f64> {
            let n = evidence.get(name)?.as_f64()?;
            (n.is_finite() && (0.0..=1.0).contains(&n) && !(n == 0.0 && n.is_sign_negative()))
                .then_some(n)
        };
        let code = number("codePresence")?;
        let test = number("testPresence")?;
        let fresh = number("executionFreshness")?;
        let stability = number("executionStability")?;
        let assertion = number("assertionDepth")?;
        let incident = number("incidentLink")?;
        let effective =
            (0.25 * code + 0.3 * test + 0.2 * fresh + 0.15 * stability + 0.1 * assertion)
                .clamp(0.0, 1.0);
        let risk = (0.2
            + 0.35 * if critical { 0.9 } else { 0.4 }
            + 0.25 * 0.3
            + 0.25 * incident
            + 0.15 * if critical { 0.7 } else { 0.3 })
        .clamp(0.2, 1.5);
        let count = [code, test, fresh, stability, assertion]
            .iter()
            .filter(|&&n| n > 0.0)
            .count() as f64;
        let confidence =
            (0.45 * (count / 5.0) + 0.35 * if test > 0.0 { 0.7 } else { 0.3 } + 0.2 * fresh)
                .clamp(0.0, 1.0);
        breakdown.push(json!({
            "unitId": unit_id,
            "displayName": display_name,
            "moduleKey": module_key,
            "effectiveCoverage": effective,
            "riskWeight": risk,
            "unitConfidence": confidence,
            "evidence": evidence,
        }));
    }
    Some(breakdown)
}

pub(super) fn compute_module_aggregates(raw: &str) -> Option<Vec<Value>> {
    let breakdown = compute_breakdown(raw)?;
    let mut groups: Vec<(String, f64, f64, usize, usize, f64)> = Vec::new();
    for unit in breakdown {
        let module_key = unit.get("moduleKey")?.as_str()?;
        let effective = unit.get("effectiveCoverage")?.as_f64()?;
        let risk = unit.get("riskWeight")?.as_f64()?;
        let confidence = unit.get("unitConfidence")?.as_f64()?;
        let group = groups.iter_mut().find(|group| group.0 == module_key);
        let group = match group {
            Some(group) => group,
            None => {
                groups.push((module_key.to_owned(), 0.0, 0.0, 0, 0, 0.0));
                groups.last_mut()?
            }
        };
        group.1 += effective * risk;
        group.2 += risk;
        group.3 += 1;
        group.4 += usize::from(effective > 0.3);
        group.5 += confidence;
    }
    Some(
        groups
            .into_iter()
            .map(
                |(module_key, coverage_sum, weight_sum, total, covered, confidence_sum)| {
                    json!({
                        "moduleKey": module_key,
                        "coverageSum": coverage_sum,
                        "weightSum": weight_sum,
                        "total": total,
                        "covered": covered,
                        "confidenceSum": confidence_sum,
                    })
                },
            )
            .collect(),
    )
}

pub(super) fn compute_gaps(raw: &str) -> Option<Vec<Value>> {
    let breakdown = compute_breakdown(raw)?;
    let inventory: Value = serde_json::from_str(raw).ok()?;
    let units = inventory.get("units")?.as_array()?;
    if units.len() != breakdown.len() {
        return None;
    }
    let mut gaps = Vec::new();
    for (unit, score) in units.iter().zip(breakdown.iter()) {
        let evidence = unit.get("evidence")?;
        let indexed = evidence.get("indexedTestPresence")?.as_f64()?;
        let test = evidence.get("testPresence")?.as_f64()?;
        let fresh = evidence.get("executionFreshness")?.as_f64()?;
        if [indexed, test, fresh]
            .iter()
            .any(|value| !value.is_finite() || !(0.0..=1.0).contains(value))
        {
            return None;
        }
        let critical = unit.get("isCritical")?.as_bool()?;
        let effective = score.get("effectiveCoverage")?.as_f64()?;
        let risk = score.get("riskWeight")?.as_f64()?;
        let needs_execution_evidence = indexed > 0.0 && fresh < 0.3;
        if effective >= 0.5 && !needs_execution_evidence {
            continue;
        }

        let priority = if needs_execution_evidence && critical {
            "medium"
        } else if effective < 0.1 && risk > 0.7 {
            "critical"
        } else if effective < 0.25 && risk > 0.5 {
            "high"
        } else if effective < 0.4 {
            "medium"
        } else {
            "low"
        };
        let mut reasons = Vec::new();
        if test == 0.0 {
            reasons.push("No automated tests mapped");
        } else if indexed > 0.0 && fresh < 0.3 {
            reasons.push("Test source found, but no imported execution evidence");
        } else if fresh < 0.3 {
            reasons.push("Tests exist but not recently executed");
        }
        if critical {
            reasons.push("Marked as critical");
        }
        if effective < 0.15 {
            reasons.push("Very low effective coverage");
        }
        let reason = if reasons.is_empty() {
            "Below coverage threshold".to_owned()
        } else {
            reasons.join("; ")
        };
        gaps.push(json!({
            "unitId": score.get("unitId")?,
            "displayName": score.get("displayName")?,
            "moduleKey": score.get("moduleKey")?,
            "effectiveCoverage": effective,
            "riskWeight": risk,
            "priority": priority,
            "reason": reason,
        }));
    }
    Some(gaps)
}

#[cfg(test)]
mod aggregate_tests {
    use super::*;

    #[test]
    fn validates_and_preserves_order_and_threshold() {
        let unit = r#"{"isCritical":false,"evidence":{"codePresence":0,"testPresence":1,"executionFreshness":0,"executionStability":0,"assertionDepth":0,"incidentLink":0}}"#;
        let one = aggregate_inventory(&format!(r#"{{"units":[{unit}]}}"#)).unwrap();
        assert_eq!(one.covered_units, 0);
        assert_eq!(one.total_units, 1);
        let two = aggregate_inventory(&format!(r#"{{"units":[{unit},{unit}]}}"#)).unwrap();
        assert_eq!(
            two.weighted_coverage_sum,
            one.weighted_coverage_sum + one.weighted_coverage_sum
        );
        assert_eq!(
            two.risk_weight_sum,
            one.risk_weight_sum + one.risk_weight_sum
        );
        assert_eq!(
            two.confidence_weighted_sum,
            one.confidence_weighted_sum + one.confidence_weighted_sum
        );
        assert_eq!(
            aggregate_inventory(r#"{"units":[]}"#).unwrap().total_units,
            0
        );
        assert!(
            aggregate_inventory(&format!(
                r#"{{"units":[{}]}}"#,
                unit.replace("\"testPresence\":1", "\"testPresence\":1e-0")
            ))
            .is_some()
        );
        for raw in [
            "bad",
            "{}",
            r#"{"units":[{}]}"#,
            &format!(
                r#"{{"units":[{}]}}"#,
                unit.replace("\"testPresence\":1", "\"testPresence\":\"1\"")
            ),
            &format!(
                r#"{{"units":[{}]}}"#,
                unit.replace("\"testPresence\":1", "\"testPresence\":2")
            ),
            &format!(
                r#"{{"units":[{}]}}"#,
                unit.replace("\"testPresence\":1", "\"testPresence\":-0.0")
            ),
        ] {
            assert!(aggregate_inventory(raw).is_none());
        }
    }

    #[test]
    fn rejects_negative_zero_and_excess_units_and_preserves_distinct_order() {
        let first = r#"{"isCritical":false,"evidence":{"codePresence":0,"testPresence":1,"executionFreshness":0,"executionStability":0,"assertionDepth":0,"incidentLink":0}}"#;
        let second = r#"{"isCritical":true,"evidence":{"codePresence":1,"testPresence":0,"executionFreshness":1,"executionStability":0,"assertionDepth":1,"incidentLink":1}}"#;
        let a = aggregate_inventory(&format!(r#"{{"units":[{first}]}}"#)).unwrap();
        let b = aggregate_inventory(&format!(r#"{{"units":[{second}]}}"#)).unwrap();
        let ab =
            aggregate_inventory(&format!(r#"{{"units":[{first},{second}],"note":"-0"}}"#)).unwrap();
        assert_eq!(
            ab.weighted_coverage_sum,
            a.weighted_coverage_sum + b.weighted_coverage_sum
        );
        assert_eq!(ab.risk_weight_sum, a.risk_weight_sum + b.risk_weight_sum);
        assert_eq!(
            ab.confidence_weighted_sum,
            a.confidence_weighted_sum + b.confidence_weighted_sum
        );
        for negative_zero in ["-0", "-0.0", "-0e10"] {
            let raw = format!(
                r#"{{"units":[{}]}}"#,
                first.replace(
                    "\"codePresence\":0",
                    &format!("\"codePresence\":{negative_zero}")
                )
            );
            assert!(aggregate_inventory(&raw).is_none());
        }
        assert!(
            aggregate_inventory(&format!(
                r#"{{"units":[{}]}}"#,
                vec![first; 100_001].join(",")
            ))
            .is_none()
        );
        assert!(
            aggregate_inventory(&format!(
                r#"{{"units":[],"padding":"{}"}}"#,
                "x".repeat(4 * 1024 * 1024)
            ))
            .is_none()
        );
    }

    #[test]
    fn breakdown_preserves_unit_order_fields_and_unrounded_scores() {
        let raw = r#"{"units":[
          {"unitId":"first","displayName":"First","moduleKey":"runs","isCritical":false,"evidence":{"codePresence":0,"indexedTestPresence":0,"testPresence":1,"executionFreshness":0,"executionStability":0,"assertionDepth":0,"incidentLink":0}},
          {"unitId":"second","displayName":"Second","moduleKey":"auth","isCritical":true,"evidence":{"codePresence":1,"indexedTestPresence":1,"testPresence":1,"executionFreshness":1,"executionStability":1,"assertionDepth":1,"incidentLink":1}}
        ]}"#;
        let rows = compute_breakdown(raw).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["unitId"], "first");
        assert!((rows[0]["effectiveCoverage"].as_f64().unwrap() - 0.3).abs() < 1e-15);
        assert!((rows[0]["riskWeight"].as_f64().unwrap() - 0.46).abs() < 1e-15);
        assert!((rows[0]["unitConfidence"].as_f64().unwrap() - 0.335).abs() < 1e-15);
        assert_eq!(rows[0]["evidence"]["indexedTestPresence"], 0);
        assert_eq!(rows[1]["unitId"], "second");
        assert!((rows[1]["effectiveCoverage"].as_f64().unwrap() - 1.0).abs() < 1e-15);
        assert!((rows[1]["riskWeight"].as_f64().unwrap() - 0.945).abs() < 1e-15);
        assert!((rows[1]["unitConfidence"].as_f64().unwrap() - 0.895).abs() < 1e-15);
        assert_eq!(
            compute_breakdown(r#"{"units":[]}"#).unwrap(),
            Vec::<Value>::new()
        );
        assert!(compute_breakdown(r#"{"units":[{"unitId":"x"}]}"#).is_none());
    }

    #[test]
    fn module_aggregates_preserve_first_seen_order_and_bun_formulas() {
        let first = r#"{"unitId":"first","displayName":"First","moduleKey":"runs","isCritical":false,"evidence":{"codePresence":0,"indexedTestPresence":0,"testPresence":1,"executionFreshness":0,"executionStability":0,"assertionDepth":0,"incidentLink":0}}"#;
        let second = r#"{"unitId":"second","displayName":"Second","moduleKey":"auth","isCritical":true,"evidence":{"codePresence":1,"indexedTestPresence":1,"testPresence":1,"executionFreshness":1,"executionStability":1,"assertionDepth":1,"incidentLink":1}}"#;
        let third = r#"{"unitId":"third","displayName":"Third","moduleKey":"runs","isCritical":false,"evidence":{"codePresence":0,"indexedTestPresence":0,"testPresence":1,"executionFreshness":0,"executionStability":0,"assertionDepth":0,"incidentLink":0}}"#;
        let raw = format!(r#"{{"units":[{first},{second},{third}]}}"#);
        let aggregates = compute_module_aggregates(&raw).unwrap();

        assert_eq!(aggregates.len(), 2);
        assert_eq!(aggregates[0]["moduleKey"], "runs");
        assert_eq!(aggregates[0]["total"], 2);
        assert_eq!(aggregates[0]["covered"], 0);
        assert!((aggregates[0]["coverageSum"].as_f64().unwrap() - 0.276).abs() < 1e-14);
        assert!((aggregates[0]["weightSum"].as_f64().unwrap() - 0.92).abs() < 1e-14);
        assert!((aggregates[0]["confidenceSum"].as_f64().unwrap() - 0.67).abs() < 1e-14);
        assert_eq!(aggregates[1]["moduleKey"], "auth");
        assert_eq!(aggregates[1]["total"], 1);
        assert_eq!(aggregates[1]["covered"], 1);
        assert!((aggregates[1]["coverageSum"].as_f64().unwrap() - 0.945).abs() < 1e-14);
        assert!((aggregates[1]["weightSum"].as_f64().unwrap() - 0.945).abs() < 1e-14);
        assert!((aggregates[1]["confidenceSum"].as_f64().unwrap() - 0.895).abs() < 1e-14);
        assert_eq!(
            compute_module_aggregates(r#"{"units":[]}"#).unwrap(),
            Vec::<Value>::new()
        );
        assert!(compute_module_aggregates(r#"{"units":[{}]}"#).is_none());
    }

    #[test]
    fn gaps_match_bun_thresholds_reason_priority_and_input_order() {
        let unit = |unit_id: &str,
                    test: f64,
                    indexed: f64,
                    fresh: f64,
                    critical: bool,
                    code: f64,
                    incident: f64,
                    stability: f64,
                    assertion: f64| {
            json!({
                "unitId": unit_id,
                "displayName": unit_id,
                "moduleKey": "synthetic",
                "isCritical": critical,
                "evidence": {
                    "codePresence": code,
                    "indexedTestPresence": indexed,
                    "testPresence": test,
                    "executionFreshness": fresh,
                    "executionStability": stability,
                    "assertionDepth": assertion,
                    "incidentLink": incident,
                }
            })
        };
        let units = vec![
            unit("low", 0.5, 0.0, 0.5, false, 0.5, 0.0, 0.5, 0.0),
            unit("medium", 1.0, 0.5, 0.0, true, 0.0, 0.0, 0.0, 0.0),
            unit("critical", 0.0, 0.0, 0.0, true, 0.0, 1.0, 0.0, 0.0),
            unit("high-first", 0.0, 0.0, 0.0, false, 0.8, 0.3, 0.0, 0.0),
            unit("high-second", 0.0, 0.0, 0.0, false, 0.8, 0.3, 0.0, 0.0),
            unit("not-gap-at-half", 0.5, 0.0, 0.5, false, 0.5, 0.0, 0.5, 0.5),
        ];
        let raw = json!({ "units": units }).to_string();
        let gaps = compute_gaps(&raw).unwrap();
        assert_eq!(
            gaps.iter()
                .map(|gap| gap["unitId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["low", "medium", "critical", "high-first", "high-second"]
        );
        assert_eq!(gaps[0]["priority"], "low");
        assert_eq!(gaps[0]["reason"], "Below coverage threshold");
        assert_eq!(gaps[1]["priority"], "medium");
        assert_eq!(gaps[2]["priority"], "critical");
        assert_eq!(
            gaps[2]["reason"],
            "No automated tests mapped; Marked as critical; Very low effective coverage"
        );
        assert_eq!(gaps[3]["priority"], "high");
        assert_eq!(gaps[4]["unitId"], "high-second");
        assert_eq!(gaps[4]["priority"], "high");
        assert_eq!(
            gaps[1]["reason"],
            "Test source found, but no imported execution evidence; Marked as critical"
        );
        assert!(compute_gaps(r#"{"units":[]}"#).unwrap().is_empty());
        assert!(compute_gaps(r#"{"units":[{}]}"#).is_none());
        let malformed_index = raw.replace(
            "\"indexedTestPresence\":0.0",
            "\"indexedTestPresence\":\"0\"",
        );
        assert!(compute_gaps(&malformed_index).is_none());
    }
}

#[cfg(test)]
mod inventory_rebuild_tests {
    use super::*;

    fn unit(unit_id: &str, keyword: &str) -> InventoryRebuildUnit {
        InventoryRebuildUnit {
            unit_id: unit_id.into(),
            unit_type: "api_endpoint".into(),
            module_key: "auth".into(),
            display_name: unit_id.into(),
            is_critical: true,
            test_keywords: vec![keyword.into()],
        }
    }

    fn input() -> InventoryRebuildInput {
        InventoryRebuildInput {
            project_id: "project-a".into(),
            include_imported_run_results: true,
            indexed_test_files: 2,
            indexed_test_unit_ids: vec!["indexed-only".into()],
            generated_at: "2026-12-19T02:00:00.000Z".into(),
            units: vec![unit("login", "auth"), unit("indexed-only", "indexed")],
        }
    }

    #[test]
    fn computes_inventory_evidence_and_preserves_catalog_order() {
        let mut results = vec![("AUTH login".into(), "passed".into()); 7];
        results.extend(vec![("auth login".into(), "failed".into()); 3]);
        let inventory = compute_inventory(&input(), &results);
        assert_eq!(inventory["projectId"], "project-a");
        assert_eq!(inventory["indexedTestFiles"], 2);
        assert_eq!(inventory["totalUnits"], 2);
        assert_eq!(inventory["generatedAt"], "2026-12-19T02:00:00.000Z");
        let units = inventory["units"].as_array().unwrap();
        assert_eq!(units[0]["unitId"], "login");
        assert_eq!(units[0]["evidence"]["codePresence"], 1.0);
        assert_eq!(units[0]["evidence"]["testPresence"], 1.0);
        assert_eq!(units[0]["evidence"]["executionFreshness"], 0.8);
        assert_eq!(units[0]["evidence"]["executionStability"], 0.4);
        assert_eq!(units[0]["evidence"]["assertionDepth"], 0.5);
        assert_eq!(units[1]["unitId"], "indexed-only");
        assert_eq!(units[1]["evidence"]["indexedTestPresence"], 1.0);
        assert_eq!(units[1]["evidence"]["testPresence"], 0.7);
        assert_eq!(units[1]["evidence"]["executionFreshness"], 0.0);
        assert_eq!(units[1]["evidence"]["executionStability"], 0.4);
        assert_eq!(units[1]["evidence"]["assertionDepth"], 0.4);
    }

    #[test]
    fn strict_stability_boundary_and_disabled_imports_match_enterprise() {
        let mut input = input();
        input.indexed_test_unit_ids.clear();
        input.units.truncate(1);
        let mut results = vec![("auth".into(), "passed".into()); 8];
        results.extend(vec![("auth".into(), "failed".into()); 2]);
        assert_eq!(
            compute_inventory(&input, &results)["units"][0]["evidence"]["executionStability"],
            0.9
        );
        input.include_imported_run_results = false;
        assert_eq!(
            compute_inventory(&input, &results)["units"][0]["evidence"]["testPresence"],
            0.0
        );
    }

    #[test]
    fn validates_project_catalog_index_receipt_and_timestamp() {
        let valid = input();
        assert!(valid_inventory_rebuild_input(&valid, "project-a"));
        assert!(!valid_inventory_rebuild_input(&valid, "project-b"));
        let mut invalid = input();
        invalid.generated_at = "not-a-time".into();
        assert!(!valid_inventory_rebuild_input(&invalid, "project-a"));
        let mut invalid = input();
        invalid.indexed_test_unit_ids.push("unknown".into());
        assert!(!valid_inventory_rebuild_input(&invalid, "project-a"));
    }
}

pub(super) async fn get_inventory(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    get_value(state, project_id, headers, "testCoverageInventory").await
}

fn valid_inventory_write(value: &Value, project_id: &str) -> bool {
    if value.get("projectId").and_then(Value::as_str) != Some(project_id)
        || value
            .get("generatedAt")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        || value
            .get("indexedTestFiles")
            .and_then(Value::as_u64)
            .is_none()
    {
        return false;
    }
    let Some(total) = value.get("totalUnits").and_then(Value::as_u64) else {
        return false;
    };
    let Some(units) = value.get("units").and_then(Value::as_array) else {
        return false;
    };
    if total > 100_000 || total as usize != units.len() {
        return false;
    }
    let evidence_fields = [
        "codePresence",
        "indexedTestPresence",
        "testPresence",
        "executionFreshness",
        "executionStability",
        "assertionDepth",
        "incidentLink",
    ];
    units.iter().all(|unit| {
        if unit.get("unitId").and_then(Value::as_str).is_none()
            || unit.get("displayName").and_then(Value::as_str).is_none()
            || unit.get("moduleKey").and_then(Value::as_str).is_none()
            || unit.get("unitType").and_then(Value::as_str).is_none()
            || unit.get("isCritical").and_then(Value::as_bool).is_none()
        {
            return false;
        }
        let Some(evidence) = unit.get("evidence").and_then(Value::as_object) else {
            return false;
        };
        evidence_fields.iter().all(|field| {
            evidence
                .get(*field)
                .and_then(Value::as_f64)
                .is_some_and(|number| {
                    number.is_finite()
                        && (0.0..=1.0).contains(&number)
                        && !(number == 0.0 && number.is_sign_negative())
                })
        })
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct InventoryWrite {
    project_id: String,
    value: String,
}

pub(super) async fn set_inventory(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<InventoryWrite>,
) -> Result<StatusCode, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    if input.project_id != project_id {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Inventory project does not match".into(),
        ));
    }
    if input.value.len() > 4 * 1024 * 1024 {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "COVERAGE_INVENTORY_TOO_LARGE",
            "Coverage inventory exceeds the size limit".into(),
        ));
    }
    let value: Value = serde_json::from_str(&input.value).map_err(|_| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_COVERAGE_INVENTORY",
            "Coverage inventory is not valid JSON".into(),
        )
    })?;
    if !valid_inventory_write(&value, &project_id) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_COVERAGE_INVENTORY",
            "Coverage inventory does not match the project contract".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let key = format!("testCoverageInventory:{project_id}");
    writer
        .execute(
            "INSERT INTO public.settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&key, &input.value],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_INVENTORY_WRITE_FAILED",
                "Unable to save coverage inventory".into(),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn rebuild_inventory(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<InventoryRebuildInput>,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    if !valid_inventory_rebuild_input(&input, &project_id) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_COVERAGE_INVENTORY_REBUILD",
            "Coverage inventory rebuild input is invalid".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "COVERAGE_INVENTORY_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;

    let mut test_results = Vec::new();
    if input.include_imported_run_results {
        let run_rows = state
            .db
            .query(
                "SELECT id FROM public.test_run WHERE \"projectId\" = $1 ORDER BY \"startTime\" DESC LIMIT 10",
                &[&project_id],
            )
            .await
            .map_err(|_| {
                ApiError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "COVERAGE_INVENTORY_READ_FAILED",
                    "Unable to read recent project runs".into(),
                )
            })?;
        let run_ids: Vec<i32> = run_rows.iter().map(|row| row.get("id")).collect();
        if !run_ids.is_empty() {
            let result_rows = state
                .db
                .query(
                    "SELECT name, status FROM public.test_result WHERE \"testRunId\" = ANY($1::integer[])",
                    &[&run_ids],
                )
                .await
                .map_err(|_| {
                    ApiError(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "COVERAGE_INVENTORY_READ_FAILED",
                        "Unable to read recent test results".into(),
                    )
                })?;
            test_results = result_rows
                .iter()
                .map(|row| (row.get("name"), row.get("status")))
                .collect();
        }
    }

    let inventory = compute_inventory(&input, &test_results);
    let serialized = serde_json::to_string(&inventory).map_err(|_| {
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "COVERAGE_INVENTORY_SERIALIZATION_FAILED",
            "Unable to serialize coverage inventory".into(),
        )
    })?;
    if serialized.len() > 4 * 1024 * 1024 {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "COVERAGE_INVENTORY_TOO_LARGE",
            "Coverage inventory exceeds the size limit".into(),
        ));
    }
    let key = format!("testCoverageInventory:{project_id}");
    writer
        .execute(
            "INSERT INTO public.settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&key, &serialized],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_INVENTORY_WRITE_FAILED",
                "Unable to save coverage inventory".into(),
            )
        })?;
    Ok(Json(inventory))
}

pub(super) async fn get_recommendations(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    get_value(state, project_id, headers, "testCoverageRecommendations").await
}

async fn get_value(
    state: AppState,
    project_id: String,
    headers: HeaderMap,
    prefix: &str,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "COVERAGE_INVENTORY_VALIDATION",
            "Invalid project".into(),
        ));
    }

    let key = format!("{prefix}:{project_id}");
    let row = state
        .db
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_INVENTORY_READ_FAILED",
                "Unable to read coverage inventory".into(),
            )
        })?;
    let value = row.map(|row| row.get::<_, String>(0));
    Ok(Json(json!({ "projectId": project_id, "value": value })))
}

pub(super) async fn get_summary_aggregate(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "COVERAGE_SUMMARY_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "COVERAGE_SUMMARY_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;

    let key = format!("testCoverageInventory:{project_id}");
    let row = state
        .db
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $2 THEN value ELSE NULL END, octet_length(value) > $2 FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key, &4_194_304_i32],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_SUMMARY_READ_FAILED",
                "Unable to read coverage inventory".into(),
            )
        })?;
    let aggregate = match row {
        None => Some(CoverageAggregate {
            weighted_coverage_sum: 0.0,
            risk_weight_sum: 0.0,
            confidence_weighted_sum: 0.0,
            total_units: 0,
            covered_units: 0,
        }),
        Some(row) if row.get::<_, bool>(1) => None,
        Some(row) => row
            .get::<_, Option<String>>(0)
            .and_then(|raw| aggregate_inventory(&raw)),
    };
    let aggregate = aggregate.map(|value| {
        json!({
            "weightedCoverageSum": value.weighted_coverage_sum,
            "riskWeightSum": value.risk_weight_sum,
            "confidenceWeightedSum": value.confidence_weighted_sum,
            "totalUnits": value.total_units,
            "coveredUnits": value.covered_units,
        })
    });
    Ok(Json(
        json!({ "projectId": project_id, "aggregate": aggregate }),
    ))
}

pub(super) async fn get_breakdown(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "COVERAGE_BREAKDOWN_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "COVERAGE_BREAKDOWN_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;

    let key = format!("testCoverageInventory:{project_id}");
    let row = state
        .db
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $2 THEN value ELSE NULL END, octet_length(value) > $2 FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key, &4_194_304_i32],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_BREAKDOWN_READ_FAILED",
                "Unable to read coverage inventory".into(),
            )
        })?;
    let breakdown = match row {
        None => Some(Vec::new()),
        Some(row) if row.get::<_, bool>(1) => None,
        Some(row) => row
            .get::<_, Option<String>>(0)
            .and_then(|raw| compute_breakdown(&raw)),
    };
    Ok(Json(
        json!({ "projectId": project_id, "breakdown": breakdown }),
    ))
}

pub(super) async fn get_module_aggregates(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "COVERAGE_MODULE_VALIDATION",
            "Invalid project".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "COVERAGE_MODULE_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;

    let key = format!("testCoverageInventory:{project_id}");
    let row = state
        .db
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $2 THEN value ELSE NULL END, octet_length(value) > $2 FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key, &4_194_304_i32],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_MODULE_READ_FAILED",
                "Unable to read coverage inventory".into(),
            )
        })?;
    let aggregates = match row {
        None => Some(Vec::new()),
        Some(row) if row.get::<_, bool>(1) => None,
        Some(row) => row
            .get::<_, Option<String>>(0)
            .and_then(|raw| compute_module_aggregates(&raw)),
    };
    Ok(Json(
        json!({ "projectId": project_id, "aggregates": aggregates }),
    ))
}

pub(super) async fn get_gaps(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    let _permit = state.read_slots.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "COVERAGE_GAPS_BUSY",
            "Rust read capacity is busy".into(),
        )
    })?;

    let key = format!("testCoverageInventory:{project_id}");
    let row = state
        .db
        .query_opt(
            "SELECT CASE WHEN octet_length(value) <= $2 THEN value ELSE NULL END, octet_length(value) > $2 FROM public.settings WHERE key = $1 LIMIT 1",
            &[&key, &4_194_304_i32],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_GAPS_READ_FAILED",
                "Unable to read coverage inventory".into(),
            )
        })?;
    let gaps = match row {
        None => Some(Vec::new()),
        Some(row) if row.get::<_, bool>(1) => None,
        Some(row) => row
            .get::<_, Option<String>>(0)
            .and_then(|raw| compute_gaps(&raw)),
    };
    Ok(Json(json!({ "projectId": project_id, "gaps": gaps })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RecommendationsWrite {
    project_id: String,
    value: String,
}

pub(super) async fn set_recommendations(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<RecommendationsWrite>,
) -> Result<StatusCode, ApiError> {
    require_internal_token(&state.token, &headers)?;
    if project_id.is_empty() || project_id.len() > 64 || project_id.contains(':') {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Invalid project".into(),
        ));
    }
    if input.project_id != project_id {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_PROJECT_ID",
            "Recommendation project does not match".into(),
        ));
    }
    if input.value.len() > 4 * 1024 * 1024 {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            "COVERAGE_RECOMMENDATIONS_TOO_LARGE",
            "Coverage recommendations exceed the size limit".into(),
        ));
    }
    let value: Value = serde_json::from_str(&input.value).map_err(|_| {
        ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_COVERAGE_RECOMMENDATIONS",
            "Coverage recommendations are not valid JSON".into(),
        )
    })?;
    if value.get("projectId").and_then(Value::as_str) != Some(project_id.as_str())
        || !value.get("items").is_some_and(Value::is_array)
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "INVALID_COVERAGE_RECOMMENDATIONS",
            "Coverage recommendations do not match the project contract".into(),
        ));
    }
    let writer = state.writer.as_ref().ok_or_else(|| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "WRITER_DISABLED",
            "Writer is disabled".into(),
        )
    })?;
    let key = format!("testCoverageRecommendations:{project_id}");
    writer
        .execute(
            "INSERT INTO public.settings (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&key, &input.value],
        )
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "COVERAGE_RECOMMENDATIONS_WRITE_FAILED",
                "Unable to save coverage recommendations".into(),
            )
        })?;
    Ok(StatusCode::NO_CONTENT)
}
