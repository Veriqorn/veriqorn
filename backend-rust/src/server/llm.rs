//! Calls to the language model that an administrator configured. All of them go
//! through [`super::outbound`], so only allowed hosts are reached.

use super::{
    ai::{
        prefix,
        secrets::{LLM_CONNECTION, Sealer},
    },
    error::HttpError,
    outbound::{OutboundRequest, OutboundResponse},
    state::ServerState,
};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use serde_json::{Map, Value, json};
use std::{collections::VecDeque, fmt, time::Duration};
use tokio::time::Instant;
use url::Url;

const OPENAI_ENDPOINT: &str = "https://api.openai.com";
const ANTHROPIC_ENDPOINT: &str = "https://api.anthropic.com";
const OLLAMA_ENDPOINT: &str = "http://localhost:11434";
const LM_STUDIO_ENDPOINT: &str = "http://host.docker.internal:1234";

/// A local model can take minutes before it answers.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);
/// An administrator waits for the result of a test.
const TEST_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest silence inside a stream.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;
const MAX_ANSWER_BYTES: usize = 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Enough for a model that thinks before it says `pong`.
const TEST_TOKENS: u32 = 600;

/// Why a call failed. The message is safe for every user: it never repeats what
/// the provider sent, which can quote the key.
#[derive(Debug)]
pub struct LlmError {
    message: String,
    /// The answer of the provider without the key, for administrators.
    detail: String,
}

impl fmt::Display for LlmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

fn failed(message: impl Into<String>) -> LlmError {
    LlmError {
        message: message.into(),
        detail: String::new(),
    }
}

fn no_answer(finish_reason: Option<&str>) -> LlmError {
    let reason = finish_reason.map_or(String::new(), |reason| {
        format!(" (finish reason: {})", prefix(reason, 40))
    });
    failed(format!(
        "LLM returned no final answer{reason}. Reduce reasoning effort or increase the output token budget."
    ))
}

fn unreachable(error: HttpError) -> LlmError {
    failed(format!("LLM request failed: {}", error.message))
}

pub struct LlmConfig {
    pub provider: String,
    pub model: String,
    /// Sent when set. The default is the choice of the provider.
    pub temperature: Option<f64>,
    api_key: String,
    endpoint: String,
    reasoning_effort: Option<String>,
}

pub struct Message {
    pub role: &'static str,
    pub content: String,
}

pub struct Answer {
    pub text: String,
    /// The exact name that the provider reports.
    pub model: String,
}

/// The configured connection, or `None` when there is none.
pub async fn load_config(state: &ServerState) -> Result<Option<LlmConfig>, HttpError> {
    let row = state
        .db()
        .await?
        .query_opt(
            "SELECT value FROM public.settings WHERE key = $1",
            &[&LLM_CONNECTION],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };
    let entries = Sealer::new(state).reveal(LLM_CONNECTION, row.get(0))?;
    Ok(entries.first().and_then(LlmConfig::parse))
}

impl LlmConfig {
    /// Reads a connection whose key is in plain text.
    pub fn parse(value: &Map<String, Value>) -> Option<Self> {
        let text = |name: &str| value.get(name).and_then(Value::as_str).unwrap_or_default();
        let mut provider = text("provider").trim().to_lowercase();
        let model = text("model").trim();
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let mut endpoint = text("endpointUrl").trim();
        if endpoint.is_empty() {
            endpoint = text("baseUrl").trim();
        }
        if provider == "local" {
            provider = if endpoint.contains("1234") {
                "lmstudio".into()
            } else {
                "ollama".into()
            };
        }
        // Inside a container, LM Studio on the same machine is not `localhost`.
        if provider == "lmstudio" && (endpoint.is_empty() || is_loopback(endpoint)) {
            endpoint = LM_STUDIO_ENDPOINT;
        }
        let effort = text("reasoningEffort");
        Some(Self {
            endpoint: endpoint.to_owned(),
            provider,
            model: model.to_owned(),
            temperature: None,
            api_key: text("apiKey").trim().to_owned(),
            reasoning_effort: ["none", "low", "medium", "high", "xhigh"]
                .contains(&effort)
                .then(|| effort.to_owned()),
        })
    }

    fn anthropic(&self) -> bool {
        self.provider == "anthropic"
    }

    fn url(&self) -> Result<String, LlmError> {
        let endpoint = match (self.endpoint.as_str(), self.provider.as_str()) {
            ("", "openai") => OPENAI_ENDPOINT,
            ("", "anthropic") => ANTHROPIC_ENDPOINT,
            ("", "ollama") => OLLAMA_ENDPOINT,
            // The key must not go to a server that nobody named.
            ("", _) => return Err(failed("This LLM provider needs an endpoint URL")),
            (endpoint, _) => endpoint,
        };
        let invalid = || failed("LLM endpoint URL is not valid");
        let mut url = Url::parse(endpoint).map_err(|_| invalid())?;
        let base = url.path().trim_end_matches('/');
        let base = if self.provider == "azure" {
            base
        } else {
            base.strip_suffix("/v1").unwrap_or(base)
        };
        let base = base.trim_end_matches('/').to_owned();
        url.set_path(&base);
        let mut path = url.path_segments_mut().map_err(|()| invalid())?;
        path.pop_if_empty();
        match self.provider.as_str() {
            "anthropic" => path.extend(["v1", "messages"]),
            "azure" => path.extend(["openai", "deployments", &self.model, "chat", "completions"]),
            _ => path.extend(["v1", "chat", "completions"]),
        };
        drop(path);
        if self.provider == "azure" {
            url.set_query(Some("api-version=2024-02-01"));
        }
        Ok(url.into())
    }

    fn headers(&self) -> Result<Vec<(HeaderName, HeaderValue)>, LlmError> {
        let json = HeaderValue::from_static("application/json");
        let mut headers = vec![(header::CONTENT_TYPE, json)];
        let (name, value) = match self.provider.as_str() {
            "anthropic" => {
                headers.push((
                    HeaderName::from_static("anthropic-version"),
                    HeaderValue::from_static("2023-06-01"),
                ));
                (HeaderName::from_static("x-api-key"), self.api_key.clone())
            }
            "azure" => (HeaderName::from_static("api-key"), self.api_key.clone()),
            "ollama" | "lmstudio" => return Ok(headers),
            _ => (header::AUTHORIZATION, format!("Bearer {}", self.api_key)),
        };
        if !self.api_key.is_empty() {
            let mut value = HeaderValue::from_str(&value)
                .map_err(|_| failed("LLM API key contains characters that HTTP does not allow"))?;
            value.set_sensitive(true);
            headers.push((name, value));
        }
        Ok(headers)
    }

    fn body(&self, messages: &[Message], max_tokens: u32, stream: bool) -> Value {
        let turns = |system: bool| {
            messages
                .iter()
                .filter(move |message| system || message.role != "system")
                .map(|message| json!({"role": message.role, "content": message.content}))
                .collect::<Vec<_>>()
        };
        let mut body = json!({"model": self.model, "max_tokens": max_tokens});
        if self.anthropic() {
            let system: Vec<_> = messages
                .iter()
                .filter(|message| message.role == "system")
                .map(|message| message.content.as_str())
                .collect();
            body["messages"] = turns(false).into();
            if !system.is_empty() {
                body["system"] = system.join("\n").into();
            }
        } else {
            body["messages"] = turns(true).into();
            if let Some(effort) = &self.reasoning_effort {
                body["reasoning_effort"] = effort.as_str().into();
            }
        }
        if let Some(temperature) = self.temperature {
            body["temperature"] = temperature.into();
        }
        if stream {
            body["stream"] = true.into();
        }
        body
    }

    /// Sends the request and returns when the provider starts to answer. When
    /// the provider refuses a parameter that the model does not take, the
    /// request is repeated without it.
    async fn request(
        &self,
        state: &ServerState,
        mut body: Value,
        timeout: Duration,
    ) -> Result<OutboundResponse, LlmError> {
        loop {
            let request = OutboundRequest {
                method: Method::POST,
                headers: self.headers()?,
                body: body.to_string().into(),
                timeout,
            };
            let response = state
                .config
                .outbound
                .request(&self.url()?, request, &state.config.trust)
                .await
                .map_err(unreachable)?;
            let status = response.status;
            if status.is_success() {
                return Ok(response);
            }
            let detail = response
                .bytes(MAX_ERROR_BYTES, Duration::from_secs(10))
                .await
                .unwrap_or_default();
            let detail = String::from_utf8_lossy(&detail);
            if status == StatusCode::BAD_REQUEST && adapt(&mut body, &detail) {
                continue;
            }
            eprintln!("The LLM provider answered {status}");
            let name = if self.anthropic() { "Anthropic" } else { "LLM" };
            return Err(LlmError {
                message: format!("{name} API error {}", status.as_u16()),
                detail: self.redact(&detail),
            });
        }
    }

    /// The start of an answer of the provider. Some quote the key they refuse.
    fn redact(&self, text: &str) -> String {
        let text = if self.api_key.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.api_key, "[key]")
        };
        prefix(text.trim(), 200).to_owned()
    }

    /// The whole answer in one JSON document.
    async fn read_answer(
        &self,
        response: OutboundResponse,
        timeout: Duration,
    ) -> Result<Answer, LlmError> {
        let bytes = response
            .bytes(MAX_RESPONSE_BYTES, timeout)
            .await
            .map_err(unreachable)?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| failed("LLM response is not valid JSON"))?;
        let (text, finish_reason) = if self.anthropic() {
            let blocks = value["content"].as_array().into_iter().flatten();
            let text: String = blocks.filter_map(|block| block["text"].as_str()).collect();
            (text.trim().to_owned(), &value["stop_reason"])
        } else {
            let choice = &value["choices"][0];
            let text = choice["message"]["content"].as_str().unwrap_or_default();
            (text.to_owned(), &choice["finish_reason"])
        };
        if text.trim().is_empty() {
            return Err(no_answer(finish_reason.as_str()));
        }
        let model = value["model"].as_str().filter(|model| !model.is_empty());
        Ok(Answer {
            text,
            model: model.unwrap_or(&self.model).to_owned(),
        })
    }
}

fn is_loopback(endpoint: &str) -> bool {
    let with_scheme = if endpoint.contains("://") {
        endpoint.to_owned()
    } else {
        format!("http://{endpoint}")
    };
    Url::parse(&with_scheme).is_ok_and(|url| {
        matches!(url.host_str(), Some("localhost" | "127.0.0.1"))
            && matches!(url.path().trim_end_matches('/'), "" | "/v1")
    })
}

/// Newer models refuse `max_tokens` or `temperature`. Changes the body and
/// returns whether another try makes sense.
fn adapt(body: &mut Value, refusal: &str) -> bool {
    let Some(body) = body.as_object_mut() else {
        return false;
    };
    if refusal.contains("max_completion_tokens")
        && let Some(limit) = body.remove("max_tokens")
    {
        body.insert("max_completion_tokens".into(), limit);
        return true;
    }
    refusal.contains("temperature") && body.remove("temperature").is_some()
}

/// The whole answer at once.
pub async fn ask(
    state: &ServerState,
    config: &LlmConfig,
    messages: &[Message],
    max_tokens: u32,
) -> Result<Answer, LlmError> {
    let body = config.body(messages, max_tokens, false);
    let response = config.request(state, body, RESPONSE_TIMEOUT).await?;
    config.read_answer(response, RESPONSE_TIMEOUT).await
}

/// [`ask`] for a caller that needs only the text.
pub async fn complete(
    state: &ServerState,
    config: &LlmConfig,
    messages: &[Message],
    max_tokens: u32,
) -> Result<String, LlmError> {
    let answer = ask(state, config, messages, max_tokens).await?;
    Ok(answer.text)
}

/// What `POST /api/v1/ai/llm/test-connections` returns. Only for administrators:
/// the message can quote the provider.
pub async fn test(state: &ServerState, config: Option<&LlmConfig>) -> Value {
    let Some(config) = config else {
        return json!({
            "success": false,
            "message": "LLM is not configured. Please save LLM settings first.",
            "latencyMs": 0, "model": "", "provider": "",
        });
    };
    let started = Instant::now();
    let messages = [Message {
        role: "user",
        content: "Reply with exactly: pong".into(),
    }];
    let reply = async {
        let body = config.body(&messages, TEST_TOKENS, false);
        let response = config.request(state, body, TEST_TIMEOUT).await?;
        config.read_answer(response, TEST_TIMEOUT).await
    }
    .await;
    let message = match &reply {
        Ok(answer) => format!(
            "Connection successful. Response: \"{}\"",
            prefix(&answer.text, 50)
        ),
        Err(LlmError { message, detail }) if detail.is_empty() => {
            format!("Connection failed: {message}")
        }
        Err(LlmError { message, detail }) => format!("Connection failed: {message}: {detail}"),
    };
    json!({
        "success": reply.is_ok(),
        "message": message,
        "latencyMs": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "model": config.model,
        "provider": config.provider,
    })
}

/// An answer that arrives in pieces. Dropping it closes the connection.
pub struct AnswerStream {
    source: Source,
    visible: bool,
    size: usize,
}

enum Source {
    Events {
        response: OutboundResponse,
        lines: Lines,
        ended: bool,
        deadline: Instant,
    },
    /// The provider ignored `stream` and sent everything at once.
    Whole(Option<String>),
}

pub async fn stream(
    state: &ServerState,
    config: &LlmConfig,
    messages: &[Message],
    max_tokens: u32,
) -> Result<AnswerStream, LlmError> {
    let body = config.body(messages, max_tokens, true);
    let response = config.request(state, body, RESPONSE_TIMEOUT).await?;
    let events = response
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"));
    let source = if events {
        Source::Events {
            response,
            lines: Lines::new(config.anthropic()),
            ended: false,
            deadline: Instant::now() + STREAM_TIMEOUT,
        }
    } else {
        let answer = config.read_answer(response, RESPONSE_TIMEOUT).await?;
        Source::Whole(Some(answer.text))
    };
    Ok(AnswerStream {
        source,
        visible: false,
        size: 0,
    })
}

impl AnswerStream {
    /// The next piece, or `None` after the last one.
    pub async fn next(&mut self) -> Result<Option<String>, LlmError> {
        let piece = self.source.next().await?;
        match &piece {
            Some(piece) => {
                self.visible |= !piece.trim().is_empty();
                self.size += piece.len();
                if self.size > MAX_ANSWER_BYTES {
                    return Err(failed("LLM answer is too long"));
                }
            }
            None if !self.visible => return Err(no_answer(None)),
            None => {}
        }
        Ok(piece)
    }
}

impl Source {
    async fn next(&mut self) -> Result<Option<String>, LlmError> {
        match self {
            Self::Whole(text) => Ok(text.take()),
            Self::Events {
                response,
                lines,
                ended,
                deadline,
            } => loop {
                if let Some(piece) = lines.pieces.pop_front() {
                    return Ok(Some(piece));
                }
                if *ended {
                    return Ok(None);
                }
                let left = deadline.saturating_duration_since(Instant::now());
                let chunk = response.chunk(left.min(IDLE_TIMEOUT)).await;
                *ended = match chunk.map_err(unreachable)? {
                    Some(data) => lines.push(&data)?,
                    None => true,
                };
            },
        }
    }
}

/// Splits server-sent events into the pieces of an answer.
struct Lines {
    anthropic: bool,
    line: Vec<u8>,
    pieces: VecDeque<String>,
}

enum Line {
    Piece(String),
    End,
    Other,
}

impl Lines {
    fn new(anthropic: bool) -> Self {
        Self {
            anthropic,
            line: Vec::new(),
            pieces: VecDeque::new(),
        }
    }

    /// Returns whether the answer has ended.
    fn push(&mut self, data: &[u8]) -> Result<bool, LlmError> {
        let mut rest = data;
        while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
            self.line.extend_from_slice(&rest[..end]);
            rest = &rest[end + 1..];
            let line = read_line(&self.line, self.anthropic)?;
            self.line.clear();
            match line {
                Line::Piece(piece) => self.pieces.push_back(piece),
                Line::End => return Ok(true),
                Line::Other => {}
            }
        }
        self.line.extend_from_slice(rest);
        if self.line.len() > MAX_LINE_BYTES {
            return Err(failed("LLM stream has a line that is too long"));
        }
        Ok(false)
    }
}

fn read_line(line: &[u8], anthropic: bool) -> Result<Line, LlmError> {
    let line = String::from_utf8_lossy(line);
    let Some(data) = line.trim().strip_prefix("data:") else {
        return Ok(Line::Other);
    };
    let data = data.trim();
    if data == "[DONE]" {
        return Ok(Line::End);
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return Ok(Line::Other);
    };
    if value["type"] == "error" || value.get("error").is_some_and(|error| !error.is_null()) {
        return Err(failed("LLM stream reported an error"));
    }
    let text = if anthropic {
        if value["type"] == "message_stop" {
            return Ok(Line::End);
        }
        (value["type"] == "content_block_delta")
            .then(|| value["delta"]["text"].as_str())
            .flatten()
    } else {
        value["choices"][0]["delta"]["content"].as_str()
    };
    Ok(match text {
        Some(text) if !text.is_empty() => Line::Piece(text.to_owned()),
        _ => Line::Other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ai::testing::{Stub, state};

    fn config(value: Value) -> LlmConfig {
        LlmConfig::parse(value.as_object().unwrap()).expect("a complete connection")
    }

    fn url(provider: &str, endpoint: &str) -> String {
        config(json!({"provider": provider, "model": "m /1", "endpointUrl": endpoint}))
            .url()
            .unwrap_or_else(|error| error.to_string())
    }

    #[test]
    fn endpoints_follow_the_provider() {
        for (provider, endpoint, expected) in [
            ("openai", "", "https://api.openai.com/v1/chat/completions"),
            (
                "custom",
                "https://llm.example.test/v1/",
                "https://llm.example.test/v1/chat/completions",
            ),
            (
                "custom",
                "https://llm.example.test/gateway",
                "https://llm.example.test/gateway/v1/chat/completions",
            ),
            ("custom", "", "This LLM provider needs an endpoint URL"),
            ("azure", "", "This LLM provider needs an endpoint URL"),
            ("local", "", "http://localhost:11434/v1/chat/completions"),
            (
                "lmstudio",
                "localhost:1234/v1",
                "http://host.docker.internal:1234/v1/chat/completions",
            ),
            ("anthropic", "", "https://api.anthropic.com/v1/messages"),
            (
                "anthropic",
                "https://llm.example.test/v1",
                "https://llm.example.test/v1/messages",
            ),
            (
                "azure",
                "https://a.example.test/",
                "https://a.example.test/openai/deployments/m%20%2F1/chat/completions?api-version=2024-02-01",
            ),
        ] {
            assert_eq!(url(provider, endpoint), expected);
        }
        assert!(LlmConfig::parse(json!({"provider": "openai"}).as_object().unwrap()).is_none());
    }

    #[test]
    fn keys_go_only_to_providers_that_take_them() {
        let headers = |provider| {
            config(json!({"provider": provider, "model": "m", "apiKey": "synthetic"}))
                .headers()
                .unwrap()
                .into_iter()
                .filter(|(_, value)| value.is_sensitive())
                .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap()))
                .collect::<Vec<_>>()
        };
        assert_eq!(headers("openai"), ["authorization: Bearer synthetic"]);
        assert_eq!(headers("anthropic"), ["x-api-key: synthetic"]);
        assert_eq!(headers("azure"), ["api-key: synthetic"]);
        assert!(headers("ollama").is_empty() && headers("lmstudio").is_empty());
    }

    #[test]
    fn a_refused_parameter_is_dropped_once() {
        let mut body = json!({"max_tokens": 5, "temperature": 0.2});
        let limit = "Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead.";
        assert!(adapt(&mut body, limit));
        assert!(adapt(&mut body, "Unsupported value: 'temperature'"));
        assert_eq!(body, json!({"max_completion_tokens": 5}));
        assert!(!adapt(&mut body, limit) && !adapt(&mut body, "temperature"));
    }

    #[test]
    fn stream_lines_of_both_protocols() {
        let read = |anthropic, chunks: &[&str]| {
            let mut lines = Lines::new(anthropic);
            let ended = chunks
                .iter()
                .any(|chunk| lines.push(chunk.as_bytes()).unwrap());
            (Vec::from(lines.pieces).concat(), ended)
        };
        let openai = [
            ": comment\n\ndata: {\"choices\":[{\"delta\":{\"con",
            "tent\":\"hi\"}}]}\r\n\ndata:{\"choices\":[{\"delta\":{\"content\":\" you\"}}]}\n",
            "data: [DONE]\n\n",
        ];
        assert_eq!(read(false, &openai), ("hi you".into(), true));
        assert_eq!(read(false, &openai[..1]), (String::new(), false));
        let anthropic = [
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"yo\"}}\n",
            "data: {\"type\":\"message_stop\"}\n",
        ];
        assert_eq!(read(true, &anthropic), ("yo".into(), true));
        assert!(read_line(br#"data: {"error":{"message":"sk-x"}}"#, false).is_err());
    }

    fn question() -> [Message; 2] {
        [("system", "Be brief"), ("user", "Why?")].map(|(role, content)| Message {
            role,
            content: content.into(),
        })
    }

    #[tokio::test]
    async fn an_openai_model_answers_after_it_has_refused_parameters() {
        let stub = Stub::start(|request| {
            let body = request.json();
            if body.get("max_tokens").is_some() {
                return (400, "Use 'max_completion_tokens' instead".into());
            }
            if body.get("temperature").is_some() {
                return (400, "Unsupported value: 'temperature'".into());
            }
            let choice = json!({"message": {"content": "Because"}, "finish_reason": "stop"});
            let answer = json!({"model": "synthetic-1", "choices": [choice]});
            (200, answer.to_string())
        })
        .await;
        let state = state(&[&stub]);
        let mut config = config(json!({
            "provider": "custom", "model": "synthetic", "apiKey": "synthetic-key",
            "baseUrl": stub.origin, "reasoningEffort": "low"
        }));
        config.temperature = Some(0.2);
        let answer = ask(&state, &config, &question(), 9).await.unwrap();
        assert_eq!((&*answer.text, &*answer.model), ("Because", "synthetic-1"));
        let requests = stub.received();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].path, "/v1/chat/completions");
        assert_eq!(requests[2].header("authorization"), "Bearer synthetic-key");
        assert_eq!(
            requests[2].json(),
            json!({
                "model": "synthetic", "max_completion_tokens": 9, "reasoning_effort": "low",
                "messages": [
                    {"role": "system", "content": "Be brief"}, {"role": "user", "content": "Why?"}
                ],
            })
        );
    }

    #[tokio::test]
    async fn anthropic_takes_the_system_text_apart_and_streams_events() {
        let stub = Stub::start(|request| {
            let text = |text: &str| json!({"type": "content_block_delta", "delta": {"text": text}});
            if request.json()["stream"] == true {
                let end = json!({"type": "message_stop"});
                let lines = [text("Be"), text("cause"), end, text("late")];
                let lines = lines.map(|line| format!("event: x\ndata: {line}\n\n"));
                return (200, lines.concat());
            }
            let blocks = json!([{"type": "thinking"}, {"type": "text", "text": " Because "}]);
            (200, json!({"content": blocks}).to_string())
        })
        .await;
        let state = state(&[&stub]);
        let config = config(json!({
            "provider": "anthropic", "model": "synthetic", "apiKey": "synthetic-key",
            "endpointUrl": format!("{}/v1", stub.origin)
        }));
        let answer = ask(&state, &config, &question(), 9).await.unwrap();
        assert_eq!((&*answer.text, &*answer.model), ("Because", "synthetic"));
        let request = &stub.received()[0];
        assert_eq!(request.path, "/v1/messages");
        assert_eq!(request.header("x-api-key"), "synthetic-key");
        assert_eq!(request.json()["system"], "Be brief");
        assert_eq!(request.json()["messages"].as_array().unwrap().len(), 1);

        let mut answer = stream(&state, &config, &question(), 9).await.unwrap();
        let mut pieces = Vec::new();
        while let Some(piece) = answer.next().await.unwrap() {
            pieces.push(piece);
        }
        assert_eq!(pieces, ["Be", "cause"]);
    }

    #[tokio::test]
    async fn a_whole_answer_or_an_empty_one_can_come_instead_of_a_stream() {
        let stub = Stub::start(|request| {
            let content = if request.json()["max_tokens"] == 1 {
                ""
            } else {
                "All"
            };
            let choice = json!({"message": {"content": content}, "finish_reason": "length"});
            (200, json!({"choices": [choice]}).to_string())
        })
        .await;
        let state = state(&[&stub]);
        let config = config(json!({
            "provider": "ollama", "model": "synthetic", "endpointUrl": stub.origin
        }));
        let mut answer = stream(&state, &config, &question(), 9).await.unwrap();
        assert_eq!(answer.next().await.unwrap().as_deref(), Some("All"));
        assert_eq!(answer.next().await.unwrap(), None);
        let error = complete(&state, &config, &question(), 1).await.unwrap_err();
        assert!(
            error.to_string().contains("finish reason: length"),
            "{error}"
        );
        assert!(stream(&state, &config, &question(), 1).await.is_err());
    }

    #[tokio::test]
    async fn an_error_never_repeats_the_key() {
        let stub = Stub::start(|request| {
            let key = request.header("authorization").to_owned();
            (401, format!("Incorrect API key provided: {key}"))
        })
        .await;
        let entry = json!({
            "provider": "openai", "model": "m", "apiKey": "synthetic-key", "baseUrl": stub.origin
        });
        let config = config(entry);
        let allowed = state(&[&stub]);
        let error = ask(&allowed, &config, &question(), 9).await.err().unwrap();
        assert_eq!(error.to_string(), "LLM API error 401");
        let report = test(&allowed, Some(&config)).await;
        assert_eq!(
            report["message"],
            "Connection failed: LLM API error 401: Incorrect API key provided: Bearer [key]"
        );
        assert_eq!(report["success"], false);
        // The request does not leave the server without a permission.
        let error = ask(&state(&[]), &config, &question(), 9)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("private"), "{error}");
        assert_eq!(stub.received().len(), 2);
    }
}
