//! The files of a run.

use super::{not_found, run_id, trace};
use crate::{
    run_reads,
    run_results::{self, AttachmentTables, StoredContent},
    server::{
        auth::ProjectViewer,
        error::HttpError,
        state::ServerState,
        storage::{self, ObjectLocation},
    },
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{
        HeaderValue,
        header::{
            CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
        },
    },
    response::{IntoResponse, Response},
};
use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use std::fmt::Write;

/// A browser may show these. Every other type is a download, because a page or
/// an SVG image from a report could run scripts in the name of the user.
const INLINE_TYPES: &[&str] = &[
    "application/json",
    "image/gif",
    "image/jpeg",
    "image/png",
    "image/webp",
    "text/plain",
    "video/mp4",
    "video/webm",
];

/// An attachment that was found, and where its content is.
pub struct Attachment {
    id: String,
    name: String,
    content_type: String,
    source: String,
    content: Content,
}

enum Content {
    Here(Bytes),
    Object(ObjectLocation),
    Missing,
}

/// Finds a file of a run. `None` when the project has no such run, or the run no
/// such file.
pub async fn find(
    state: &ServerState,
    project: &str,
    run_id: i32,
    id: &str,
) -> Result<Option<Attachment>, HttpError> {
    let db = state.db().await?;
    let tables = AttachmentTables::ALL;
    let found = run_results::fetch_attachment(&**db, tables, project, run_id, id, i32::MAX).await?;
    let Some(found) = found else {
        return Ok(None);
    };
    let text = |name| found.row.get::<_, Option<String>>(name).unwrap_or_default();
    let here = match found.content {
        StoredContent::Bytes(content) => content.map(Bytes::from),
        StoredContent::Text(content) => content.and_then(decode),
    };
    Ok(Some(Attachment {
        id: text("id"),
        name: text("name"),
        content_type: text("type"),
        source: text("source"),
        content: match here {
            Some(content) => Content::Here(content),
            None => ObjectLocation::from_row(&found.row)?.map_or(Content::Missing, Content::Object),
        },
    }))
}

/// Old rows have plain text, or `base64:` and the bytes.
fn decode(content: String) -> Option<Bytes> {
    // As forgiving as the decoder of Bun, which wrote and read these rows.
    const FORGIVING: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    if content.is_empty() {
        return None;
    }
    let Some(encoded) = content.strip_prefix("base64:") else {
        return Some(content.into());
    };
    let encoded: String = encoded.split_ascii_whitespace().collect();
    FORGIVING.decode(encoded).ok().map(Bytes::from)
}

impl Attachment {
    /// Whether the trace viewer can open it.
    pub fn is_trace(&self) -> bool {
        trace::is_trace(&self.name, &self.content_type, &self.source)
    }

    /// The name to save the file under. It has no path.
    pub fn file_name(&self) -> String {
        let name = [&self.source, &self.name]
            .into_iter()
            .map(|name| clean(name))
            .find(|name| !name.is_empty());
        name.unwrap_or_else(|| format!("attachment-{}", self.id))
    }

    /// Opens the content. `None` when nothing has it.
    pub async fn open(self, state: &ServerState) -> Result<Option<Body>, HttpError> {
        Ok(match self.content {
            Content::Here(content) => Some(content.into()),
            Content::Object(location) => storage::read(state, &location)
                .await?
                .map(storage::Object::into_body),
            Content::Missing => None,
        })
    }
}

fn clean(name: &str) -> String {
    let mut clean = String::new();
    for c in name.trim().chars() {
        if !(c.is_control() || "\\/:*?\"<>|".contains(c)) {
            clean.push(c);
        } else if !clean.ends_with('_') {
            clean.push('_');
        }
    }
    clean
}

/// The value of `Content-Disposition`. Old clients read `filename`, which takes
/// only ASCII.
pub fn disposition(kind: &str, file_name: &str) -> HeaderValue {
    let ascii: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_control() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut value = format!("{kind}; filename=\"{}\"", ascii.replace(['"', '\\'], "_"));
    if ascii != file_name {
        value.push_str("; filename*=UTF-8''");
        for byte in file_name.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                value.push(byte.into());
            } else {
                let _ = write!(value, "%{byte:02X}");
            }
        }
    }
    HeaderValue::try_from(value).expect("printable ASCII")
}

/// A media type without its parameters, in lower case.
pub fn essence(content_type: &str) -> String {
    let essence = content_type.split(';').next().unwrap_or_default();
    essence.trim().to_ascii_lowercase()
}

/// The value of `Content-Type` when a browser may show the file. It is written
/// anew: a browser could find another type in a value that is not well formed.
fn inline_type(content_type: &str) -> Option<HeaderValue> {
    let essence = essence(content_type);
    let known = INLINE_TYPES.iter().find(|known| **known == essence)?;
    let mut charset = None;
    for parameter in content_type.split(';').skip(1).map(str::trim) {
        if parameter.is_empty() {
            continue;
        }
        let (name, value) = parameter.split_once('=')?;
        let quoted = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'));
        let is_valid = match quoted {
            Some(text) => text
                .chars()
                .all(|c| !(c.is_control() || matches!(c, '"' | '\\'))),
            None => is_token(value),
        };
        if !is_token(name) || !is_valid {
            return None;
        }
        if name.eq_ignore_ascii_case("charset") {
            charset = Some(quoted.unwrap_or(value)).filter(|charset| is_token(charset));
            charset?;
        }
    }
    let is_text = known.starts_with("text/") || known.ends_with("/json");
    match charset.filter(|_| is_text) {
        Some(charset) => HeaderValue::try_from(format!("{known}; charset={charset}")).ok(),
        None => Some(HeaderValue::from_static(known)),
    }
}

/// A word in the sense of RFC 9110.
fn is_token(text: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte);
    !text.is_empty() && text.bytes().all(allowed)
}

pub async fn download(
    State(state): State<ServerState>,
    access: ProjectViewer,
    Path((_, run, id)): Path<(String, String, String)>,
) -> Result<Response, HttpError> {
    send(&state, &access.project_id, &run, &id).await
}

/// The download for a user who may view the project.
pub async fn send(
    state: &ServerState,
    project: &str,
    run: &str,
    id: &str,
) -> Result<Response, HttpError> {
    let run = run_id(run)?;
    let Some(attachment) = find(state, project, run, id).await? else {
        let db = state.db().await?;
        let run_sql = run_reads::RUN_SQL;
        return Err(match db.query_opt(run_sql, &[&run, &project]).await? {
            Some(_) => HttpError::not_found("ATTACHMENT_NOT_FOUND", "Attachment not found"),
            None => not_found(run),
        });
    };
    let (kind, content_type) = match inline_type(&attachment.content_type) {
        Some(content_type) => ("inline", content_type),
        None => (
            "attachment",
            HeaderValue::from_static("application/octet-stream"),
        ),
    };
    let disposition = disposition(kind, &attachment.file_name());
    let body = attachment.open(state).await?.ok_or_else(|| {
        HttpError::not_found(
            "ATTACHMENT_CONTENT_NOT_FOUND",
            "Attachment content not available",
        )
    })?;
    Ok(file_response(state, content_type, disposition, body))
}

/// A response with a file of a report, which may be anything. The policy gives a
/// browser that opens it no script and no access to the origin of the server.
pub fn file_response(
    state: &ServerState,
    content_type: HeaderValue,
    disposition: HeaderValue,
    body: Body,
) -> Response {
    let policy = format!(
        "default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'; \
         frame-ancestors 'self' {}; sandbox",
        state.config.cors_origins.join(" ")
    );
    let policy = HeaderValue::try_from(policy)
        .unwrap_or_else(|_| HeaderValue::from_static("default-src 'none'; sandbox"));
    let headers = [
        (CONTENT_TYPE, content_type),
        (CONTENT_DISPOSITION, disposition),
        (CONTENT_SECURITY_POLICY, policy),
        (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
    ];
    (headers, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe_in_a_header() {
        let value = |name: &str| disposition("inline", name).to_str().unwrap().to_owned();
        assert_eq!(value("a b.txt"), "inline; filename=\"a b.txt\"");
        assert_eq!(
            value("лог.txt"),
            "inline; filename=\"___.txt\"; filename*=UTF-8''%D0%BB%D0%BE%D0%B3.txt"
        );
        assert_eq!(
            value("a\"b\r\nc"),
            "inline; filename=\"a_b__c\"; filename*=UTF-8''a%22b%0D%0Ac"
        );
        assert_eq!(clean(" ../a//b\r\n.txt "), ".._a_b_.txt");
    }

    #[test]
    fn only_harmless_types_are_shown() {
        let shown = |value: &str| inline_type(value).map(|v| v.to_str().unwrap().to_owned());
        for (stored, sent) in [
            ("image/png", "image/png"),
            (" Image/PNG ;", "image/png"),
            ("image/png; x=y", "image/png"),
            ("Text/Plain; Charset=\"UTF-8\"", "text/plain; charset=UTF-8"),
            (
                "application/json;charset=utf-8",
                "application/json; charset=utf-8",
            ),
            ("video/webm; codecs=\"vp8, vorbis\"", "video/webm"),
        ] {
            assert_eq!(shown(stored).as_deref(), Some(sent), "{stored}");
        }
        for hidden in [
            "",
            "text/html",
            "image/svg+xml",
            "text/plain,text/html",
            "image/png,text/html",
            // A browser takes the last type of a list.
            "image/png;x=,text/html",
            "image/png;x=y,text/html",
            "image/png;x=\"y\",text/html",
            "image/png;,text/html",
            "image/png; text/html",
            "image/png;=y",
            "text/plain; charset=\"a b\"",
            "text/plain; x=\ny",
            "text/plain; x=\"\r\n\"",
        ] {
            assert_eq!(shown(hidden), None, "{hidden}");
        }
    }

    #[test]
    fn old_content_is_text_or_base64() {
        let read = |content: &str| decode(content.to_owned());
        assert_eq!(read("plain").unwrap(), "plain");
        assert_eq!(read("base64:aGVs\nbG8").unwrap(), "hello");
        assert_eq!(read("base64:aGVsbG8=").unwrap(), "hello");
        assert_eq!(read(""), None);
        assert_eq!(read("base64:%"), None);
    }
}
