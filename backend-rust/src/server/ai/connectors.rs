//! Sentry, Kibana and Grafana as sources of evidence about a failure.

pub use super::phrase::Subject;

use super::{
    phrase, prefix,
    secrets::{CONNECTORS, Sealer},
};
use crate::server::{
    error::HttpError,
    outbound::{OutboundRequest, OutboundResponse},
    state::ServerState,
};
use axum::{
    body::Bytes,
    http::{HeaderValue, Method, StatusCode, header},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};
use tokio::task::JoinSet;
use url::Url;

pub const KINDS: [&str; 3] = ["sentry", "kibana", "grafana"];
const TEST_TIMEOUT: Duration = Duration::from_secs(8);
const EVIDENCE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = 1024 * 1024;
/// How many connectors one analysis asks.
const MAX_CONNECTORS: usize = 20;

pub struct Connector {
    id: String,
    name: String,
    kind: &'static str,
    url: String,
    token: String,
    query: String,
    enabled: bool,
}

pub struct Evidence {
    pub source: &'static str,
    pub title: String,
    /// The address without its query, which can hold private data.
    pub uri: String,
    pub snippet: String,
}

impl Connector {
    fn parse(entry: &Map<String, Value>, index: usize) -> Option<Self> {
        let text = |name: &str| {
            let value = entry.get(name).and_then(Value::as_str).unwrap_or_default();
            Some(value.trim()).filter(|value| !value.is_empty())
        };
        let kind = text("type")?.to_ascii_lowercase();
        let kind = KINDS.into_iter().find(|known| *known == kind)?;
        let or = |value: Option<&str>, other: String| value.map_or(other, str::to_owned);
        Some(Self {
            id: or(text("id"), format!("{kind}-{}", index + 1)),
            name: or(text("name"), format!("{kind} connector")),
            kind,
            url: text("url").or(text("endpointUrl"))?.to_owned(),
            token: or(text("authToken").or(text("apiKey")), String::new()),
            query: or(text("query"), String::new()),
            enabled: entry.get("enabled") != Some(&Value::Bool(false)),
        })
    }
}

/// The connectors that the settings name.
pub async fn configured(state: &ServerState) -> Result<Vec<Connector>, HttpError> {
    let sealer = Sealer::new(state);
    let mut seen = HashSet::new();
    let mut connectors = Vec::new();
    for setting in CONNECTORS {
        let Some(raw) = super::read_setting(state, setting).await? else {
            continue;
        };
        let entries = sealer.reveal(setting, &raw)?;
        let parsed = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| Connector::parse(entry, index));
        for connector in parsed {
            if seen.insert((connector.id.clone(), connector.kind, connector.url.clone())) {
                connectors.push(connector);
            }
        }
    }
    Ok(connectors)
}

async fn get(
    state: &ServerState,
    kind: &str,
    url: &str,
    token: &str,
    timeout: Duration,
) -> Result<OutboundResponse, HttpError> {
    let accept = HeaderValue::from_static("application/json, text/plain;q=0.9, */*;q=0.1");
    let mut headers = vec![(header::ACCEPT, accept)];
    if !token.is_empty() {
        let scheme = if kind == "kibana" { "ApiKey" } else { "Bearer" };
        let mut value = HeaderValue::from_str(&format!("{scheme} {token}")).map_err(|_| {
            HttpError::bad_request("CONNECTOR_VALIDATION", "The auth token is not valid")
        })?;
        value.set_sensitive(true);
        headers.push((header::AUTHORIZATION, value));
    }
    let request = OutboundRequest {
        method: Method::GET,
        headers,
        body: Bytes::new(),
        timeout,
    };
    let config = &state.config;
    config.outbound.request(url, request, &config.trust).await
}

/// Checks that a connector answers. An empty token means the stored one of a
/// connector with the same address.
pub async fn test(
    state: &ServerState,
    kind: &'static str,
    url: &str,
    token: &str,
) -> Result<Value, HttpError> {
    let mut token = token.to_owned();
    if token.is_empty() {
        let same = |stored: &str| stored.trim_end_matches('/') == url.trim_end_matches('/');
        let stored = configured(state).await?.into_iter();
        token = stored
            .filter(|connector| connector.kind == kind && same(&connector.url))
            .find_map(|connector| Some(connector.token).filter(|token| !token.is_empty()))
            .unwrap_or_default();
    }
    let started = Instant::now();
    let answer = get(state, kind, url, &token, TEST_TIMEOUT).await;
    let (success, message) = match answer {
        Ok(response) => {
            let status = response.status.as_u16();
            if response.status.is_success() {
                let message = format!("Connector {kind} reachable (HTTP {status}).");
                (true, message)
            } else {
                (false, format!("Connector {kind} returned HTTP {status}"))
            }
        }
        Err(error) if error.status == StatusCode::BAD_GATEWAY => {
            (false, format!("Connector {kind} failed: {}", error.message))
        }
        // The policy of the installation forbids the address.
        Err(error) => return Err(error),
    };
    Ok(json!({
        "success": success,
        "latencyMs": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "message": message,
    }))
}

/// Asks all enabled connectors at once. Problems become warnings.
pub async fn evidence(state: &ServerState, subject: &Subject) -> (Vec<Evidence>, Vec<String>) {
    let connectors = match configured(state).await {
        Ok(connectors) => connectors,
        Err(error) => return (Vec::new(), vec![format!("Connectors: {}", error.message)]),
    };
    let mut tasks = JoinSet::new();
    let enabled = connectors.into_iter().filter(|connector| connector.enabled);
    for (index, connector) in enabled.take(MAX_CONNECTORS).enumerate() {
        let (state, subject) = (state.clone(), subject.clone());
        tasks.spawn(async move { (index, ask(&state, &connector, &subject).await) });
    }
    let mut answers = tasks.join_all().await;
    answers.sort_by_key(|(index, _)| *index);
    let (mut evidence, mut warnings) = (Vec::new(), Vec::new());
    for (_, answer) in answers {
        match answer {
            Ok(item) => evidence.extend(item),
            Err(warning) => warnings.push(warning),
        }
    }
    (evidence, warnings)
}

async fn ask(
    state: &ServerState,
    connector: &Connector,
    subject: &Subject,
) -> Result<Option<Evidence>, String> {
    let name = &connector.name;
    let failed =
        |error: HttpError| format!("Connector {name} evidence fetch failed: {}", error.message);
    let url =
        address(connector, subject).map_err(|problem| format!("Connector {name} {problem}."))?;
    let response = get(
        state,
        connector.kind,
        url.as_str(),
        &connector.token,
        EVIDENCE_TIMEOUT,
    )
    .await
    .map_err(failed)?;
    if !response.status.is_success() {
        let status = response.status.as_u16();
        return Err(format!("Connector {name} returned HTTP {status}."));
    }
    let answer = response.bytes(MAX_ANSWER, EVIDENCE_TIMEOUT).await;
    let answer = String::from_utf8_lossy(&answer.map_err(failed)?).into_owned();
    let parsed: Option<Value> = serde_json::from_str(answer.trim()).ok();
    let text = match &parsed {
        Some(value) => format!("{value:#}"),
        None => answer.trim().to_owned(),
    };
    if text.is_empty() {
        return Ok(None);
    }
    let title = match &parsed {
        Some(value) => title(value),
        None => text.lines().next().map(str::to_owned),
    };
    let mut uri = url;
    uri.set_query(None);
    uri.set_fragment(None);
    Ok(Some(Evidence {
        source: connector.kind,
        title: title.map_or_else(
            || format!("{name} evidence"),
            |title| prefix(&title, 180).to_owned(),
        ),
        uri: uri.into(),
        snippet: prefix(&text, 1000).to_owned(),
    }))
}

/// Puts the texts into the address: in place of `{query}` and `{testName}`, and as
/// the parameter `q` when the connector has a query of its own.
fn address(connector: &Connector, subject: &Subject) -> Result<Url, &'static str> {
    let mut url = phrase::fill_address(connector.kind, &connector.url, subject)?;
    let own = phrase::fill(connector.kind, &connector.query, subject)?;
    if !own.is_empty()
        && !url
            .query_pairs()
            .any(|(name, _)| name == "q" || name == "query")
    {
        url.query_pairs_mut().append_pair("q", &own);
    }
    Ok(url)
}

/// The first text in a JSON document that looks like a title.
fn title(value: &Value) -> Option<String> {
    let mut queue: VecDeque<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        other => VecDeque::from([other]),
    };
    for _ in 0..1000 {
        let value = queue.pop_front()?;
        for name in ["title", "message", "error", "name", "summary", "status"] {
            if let Some(text) = value[name].as_str().filter(|text| !text.is_empty()) {
                return Some(text.to_owned());
            }
        }
        match value {
            Value::Object(object) => queue.extend(object.values().take(5)),
            Value::Array(items) => queue.extend(items.iter().take(5)),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_query_goes_into_the_address() {
        let url = |url: &str, query: &str| {
            let entry = json!({"type": "Sentry", "url": url, "query": query});
            let connector = Connector::parse(entry.as_object().unwrap(), 0).unwrap();
            assert_eq!(connector.id, "sentry-1");
            let subject = Subject::new("pays", "pay & go").unwrap();
            address(&connector, &subject).unwrap().to_string()
        };
        assert_eq!(
            url("https://s.example.test/{query}/x", ""),
            "https://s.example.test/%22pay%20%26%20go%22/x"
        );
        assert_eq!(
            url(
                "https://s.example.test/issues?limit=5",
                "is:open {testName} {query}"
            ),
            "https://s.example.test/issues?limit=5&q=is%3Aopen+%22pays%22+%22pay+%26+go%22"
        );
        assert_eq!(
            url("https://s.example.test/?q=x", "is:open"),
            "https://s.example.test/?q=x"
        );
    }

    #[test]
    fn a_title_is_found_inside_an_answer() {
        let nested = json!([{"items": [{"title": "Payment failed"}]}, {"name": "second"}]);
        assert_eq!(title(&nested).as_deref(), Some("second"));
        assert_eq!(
            title(&json!({"a": [{"message": "x"}]})).as_deref(),
            Some("x")
        );
        assert_eq!(title(&json!([1, 2])), None);
    }
}
