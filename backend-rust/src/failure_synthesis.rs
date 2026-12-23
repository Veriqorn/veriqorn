pub(crate) struct PromptInput {
    pub(crate) test_name: String,
    pub(crate) failure_message: String,
    pub(crate) stack_trace: String,
    pub(crate) evidence: Vec<PromptEvidence>,
}

pub(crate) struct PromptEvidence {
    pub(crate) source: String,
    pub(crate) title: String,
    pub(crate) uri: String,
    pub(crate) snippet: Option<String>,
    pub(crate) relevance_score: f64,
}

fn prefix(value: &str, limit: usize) -> Option<&str> {
    let mut units = 0;
    for (index, c) in value.char_indices() {
        if units == limit {
            return Some(&value[..index]);
        }
        units += c.len_utf16();
        if units > limit {
            return None;
        }
    }
    Some(value)
}

pub(crate) fn prompt(input: &PromptInput) -> Option<String> {
    if input.evidence.len() > 1000
        || input.test_name.len() + input.failure_message.len() + input.stack_trace.len() > 262144
    {
        return None;
    }
    let mut rows = Vec::new();
    for (index, item) in input.evidence.iter().take(10).enumerate() {
        if item.source.len()
            + item.title.len()
            + item.uri.len()
            + item.snippet.as_ref().map_or(0, String::len)
            > 262144
        {
            return None;
        }
        let score = item.relevance_score;
        if !score.is_finite()
            || score.abs() > 1_000_000.0
            || (score == 0.0 && score.is_sign_negative())
        {
            return None;
        }
        let mut lines = vec![format!(
            "{}. [{}] {} ({:.2})",
            index + 1,
            item.source,
            item.title,
            score
        )];
        if !item.uri.is_empty() {
            lines.push(format!("   {}", item.uri));
        }
        if let Some(snippet) = &item.snippet
            && !snippet.is_empty()
        {
            lines.push(format!("   {}", prefix(snippet, 500)?));
        }
        rows.push(lines.join("\n"));
    }
    let mut sections = vec![format!("Test: {}", input.test_name)];
    if !input.failure_message.is_empty() {
        sections.push(format!(
            "Failure message: {}",
            prefix(&input.failure_message, 2000)?
        ));
    }
    if !input.stack_trace.is_empty() {
        sections.push(format!(
            "Stack trace:\n{}",
            prefix(&input.stack_trace, 4000)?
        ));
    }
    sections.push("Ranked evidence:".into());
    sections.push(if rows.is_empty() {
        "No ranked evidence found.".into()
    } else {
        rows.join("\n")
    });
    sections.push("Produce the JSON analysis now.".into());
    Some(sections.join("\n\n"))
}

pub(crate) struct Evidence {
    pub(crate) title: String,
    pub(crate) source: String,
}

fn title_without_extension(title: &str) -> &str {
    let basename = title
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(title);
    match basename.rsplit_once('.') {
        Some((base, suffix))
            if !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
        {
            base
        }
        _ => basename,
    }
}

fn describe_evidence(evidence: &Evidence) -> String {
    let title = &evidence.title;
    match evidence.source.as_str() {
        "trace" => format!("Stack trace frames point to {title}."),
        "logs" => format!("Failure logs suggest instability around {title}."),
        "history" => format!("Historical executions indicate recurring failures near {title}."),
        "sentry" | "kibana" | "grafana" => {
            format!("External {} evidence indicates {title}.", evidence.source)
        }
        _ => format!(
            "Potential issue localized near {}.",
            title_without_extension(title)
        ),
    }
}

/// The summary and the likely causes that the evidence shows without a model.
pub(crate) fn synthesis(run_id: &str, evidence: &[Evidence]) -> (String, Vec<String>) {
    if evidence.is_empty() {
        return (
            "No ranked evidence found for this failure context.".to_owned(),
            vec![
                "Insufficient indexed evidence for deterministic hypothesis generation.".to_owned(),
            ],
        );
    }
    let count = evidence.len();
    let summary = format!(
        "Likely failure area identified from {count} ranked evidence item(s) for run {run_id}."
    );
    let causes = evidence
        .iter()
        .take(5)
        .enumerate()
        .map(|(index, evidence)| format!("{}. {}", index + 1, describe_evidence(evidence)))
        .collect();
    (summary, causes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(evidence: Vec<PromptEvidence>) -> PromptInput {
        PromptInput {
            test_name: "case".into(),
            failure_message: "failed".into(),
            stack_trace: "stack".into(),
            evidence,
        }
    }

    fn evidence(source: &str, title: &str, relevance_score: f64) -> PromptEvidence {
        PromptEvidence {
            source: source.into(),
            title: title.into(),
            uri: "uri".into(),
            snippet: Some("snippet".into()),
            relevance_score,
        }
    }

    #[test]
    fn prompt_matches_sections_and_rejects_ambiguous_values() {
        let mut input = input(vec![evidence("trace", "frame", 1.0)]);
        assert_eq!(
            prompt(&input).as_deref(),
            Some(
                "Test: case\n\nFailure message: failed\n\nStack trace:\nstack\n\nRanked evidence:\n\n1. [trace] frame (1.00)\n   uri\n   snippet\n\nProduce the JSON analysis now."
            )
        );
        input.evidence[0].relevance_score = 0.89;
        assert!(prompt(&input).unwrap().contains("(0.89)"));
        input.evidence[0].relevance_score = 1_000_001.0;
        assert!(prompt(&input).is_none());
        input.evidence.clear();
        input.failure_message = format!("{}🚀", "x".repeat(1999));
        assert!(prompt(&input).is_none());
    }

    #[test]
    fn prompt_rounds_relevance_to_two_places() {
        let prompt = prompt(&input(vec![
            evidence("trace", "a", 0.89),
            evidence("trace", "b", 1.005),
            evidence("trace", "c", 0.125),
        ]))
        .unwrap();
        for rounded in ["(0.89)", "(1.00)", "(0.12)"] {
            assert!(prompt.contains(rounded), "{rounded}");
        }
    }

    #[test]
    fn synthesis_ranks_the_first_five_pieces_of_evidence() {
        let known = [
            ("trace", "synthetic stack"),
            ("repository", "C:\\fixture\\checkout.TS/"),
            ("history", "two runs"),
            ("kibana", "log signal"),
            ("logs", "connection warning"),
            ("repository", "discarded.java"),
        ]
        .map(|(source, title)| Evidence {
            source: source.into(),
            title: title.into(),
        });
        let (summary, causes) = synthesis("7", &known);
        assert_eq!(
            summary,
            "Likely failure area identified from 6 ranked evidence item(s) for run 7."
        );
        assert_eq!(
            causes,
            [
                "1. Stack trace frames point to synthetic stack.",
                "2. Potential issue localized near checkout.",
                "3. Historical executions indicate recurring failures near two runs.",
                "4. External kibana evidence indicates log signal.",
                "5. Failure logs suggest instability around connection warning."
            ]
        );
        let (summary, causes) = synthesis("0", &[]);
        assert_eq!(
            summary,
            "No ranked evidence found for this failure context."
        );
        assert_eq!(
            causes,
            ["Insufficient indexed evidence for deterministic hypothesis generation."]
        );
    }
}
