//! Reads `multipart/form-data` from the temporary copy of a request.
//!
//! The parsers for streams keep a part without an end in memory. This one reads
//! a file, and its memory does not depend on what the client sends.

use super::{
    invalid,
    report::MAX_FILES,
    spool::{Slice, SliceReader},
    too_large,
};
use crate::server::{db::percent_decode, error::HttpError};
use memchr::memmem::Finder;
use serde_json::{Map, Value};
use std::io::{self, Read};

/// The names and the types of one part.
const MAX_HEADERS: usize = 8 * 1024;
const MAX_FIELDS: usize = 100;
const MAX_FIELD: u64 = 64 * 1024;
/// RFC 2046 allows 70 characters.
const MAX_BOUNDARY: usize = 200;
const BLOCK: u64 = 64 * 1024;

pub struct Form {
    /// The text fields that are not blank. Of two with one name the first stays.
    pub fields: Value,
    /// The parts with the name `file`.
    pub files: Vec<Upload>,
}

pub struct Upload {
    /// Without a path.
    pub name: String,
    content_type: String,
    pub content: Slice,
}

impl Upload {
    pub fn is_zip(&self) -> bool {
        self.content_type.to_lowercase().contains("zip")
            || self.name.to_lowercase().ends_with(".zip")
    }
}

pub fn unreadable() -> HttpError {
    invalid("The request body is not a readable upload")
}

/// The boundary in the `Content-Type` of a form.
pub fn boundary(content_type: &str) -> Option<String> {
    let (essence, _) = content_type.split_once(';')?;
    if !essence.trim().eq_ignore_ascii_case("multipart/form-data") {
        return None;
    }
    parameter(content_type, "boundary")
        .filter(|boundary| !boundary.is_empty() && boundary.len() <= MAX_BOUNDARY)
}

/// Finds a parameter of a header such as `form-data; name="file"`.
fn parameter(header: &str, wanted: &str) -> Option<String> {
    let mut rest = header.split_once(';')?.1;
    loop {
        let (name, after) = rest.split_once('=')?;
        let after = after.trim_start();
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (mut value, mut escaped, mut end) = (String::new(), false, quoted.len());
                for (at, c) in quoted.char_indices() {
                    if escaped {
                        // A browser sends a backslash as it is.
                        if c != '"' {
                            value.push('\\');
                        }
                        value.push(c);
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        end = at + 1;
                        break;
                    } else {
                        value.push(c);
                    }
                }
                let next = &quoted[end..];
                (value, next.split_once(';').map_or("", |(_, next)| next))
            }
            None => {
                let (value, next) = after.split_once(';').unwrap_or((after, ""));
                (value.trim().to_owned(), next)
            }
        };
        if name.trim().eq_ignore_ascii_case(wanted) {
            return Some(value);
        }
        rest = next;
    }
}

/// `filename*=utf-8''%D1%8F.json`, which some clients send for other alphabets.
fn extended(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let encoded = parts.nth(1)?;
    charset
        .eq_ignore_ascii_case("utf-8")
        .then(|| percent_decode(encoded))?
}

fn base_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    name.trim().to_owned()
}

pub fn parse(body: &Slice, boundary: &str) -> Result<Form, HttpError> {
    let mut scanner = Scanner::new(body);
    let (mut fields, mut files) = (Map::new(), Vec::new());
    let mut texts = 0;
    let failed = |error: io::Error| HttpError::internal(error);

    let first = format!("--{boundary}");
    let delimiter = format!("\r\n--{boundary}");
    let delimiter = Finder::new(&delimiter);
    let (line_end, head_end) = (Finder::new("\r\n"), Finder::new("\r\n\r\n"));
    if !scanner.starts_with(first.as_bytes()).map_err(failed)? {
        scanner
            .skip_past(&delimiter)
            .map_err(failed)?
            .ok_or_else(unreadable)?;
    }
    loop {
        if scanner.starts_with(b"--").map_err(failed)? {
            break;
        }
        // Spaces may follow the boundary.
        let padding = scanner.take_until(&line_end, 256).map_err(failed)?;
        let padding = padding.ok_or_else(unreadable)?;
        if padding.iter().any(|byte| !b" \t".contains(byte)) {
            return Err(unreadable());
        }
        let head = scanner.take_until(&head_end, MAX_HEADERS).map_err(failed)?;
        let head = String::from_utf8_lossy(&head.ok_or_else(unreadable)?).into_owned();
        let start = scanner.offset;
        let end = scanner.skip_past(&delimiter).map_err(failed)?;
        let end = end.ok_or_else(unreadable)?;
        let content = body.part(start, end - start).ok_or_else(unreadable)?;

        let header = |wanted: &str| {
            head.split("\r\n").find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case(wanted)
                    .then(|| value.trim())
            })
        };
        let disposition = header("content-disposition").unwrap_or_default();
        let name = parameter(disposition, "name").unwrap_or_default();
        let file_name = parameter(disposition, "filename*")
            .and_then(|name| extended(&name))
            .or_else(|| parameter(disposition, "filename"));
        if let Some(file_name) = file_name {
            let file_name = base_name(&file_name);
            // A browser sends an empty file for an input without a choice.
            if name != "file" || file_name.is_empty() {
                continue;
            }
            if files.len() == MAX_FILES {
                return Err(too_many_files());
            }
            files.push(Upload {
                name: file_name,
                content_type: header("content-type").unwrap_or_default().to_owned(),
                content,
            });
        } else {
            texts += 1;
            if texts > MAX_FIELDS || content.len() > MAX_FIELD {
                return Err(too_large("The import form has too much text"));
            }
            let text = content.bytes().map_err(failed)?;
            let text = String::from_utf8_lossy(&text).trim().to_owned();
            if !text.is_empty() {
                fields.entry(name).or_insert(Value::String(text));
            }
        }
    }
    Ok(Form {
        fields: fields.into(),
        files,
    })
}

fn too_many_files() -> HttpError {
    too_large(format!("An import may contain at most {MAX_FILES} files"))
}

/// Goes through a file from the start to the end.
struct Scanner {
    source: SliceReader,
    buffer: Vec<u8>,
    /// The start of what is left of the buffer.
    at: usize,
    /// The place of `at` in the file.
    offset: u64,
}

impl Scanner {
    fn new(source: &Slice) -> Self {
        Self {
            source: source.reader(),
            buffer: Vec::new(),
            at: 0,
            offset: 0,
        }
    }

    fn left(&self) -> &[u8] {
        &self.buffer[self.at..]
    }

    fn consume(&mut self, len: usize) {
        self.at += len;
        self.offset += len as u64;
    }

    /// Reads another block. `false` means the end of the file.
    fn more(&mut self) -> io::Result<bool> {
        self.buffer.drain(..self.at);
        self.at = 0;
        let read = (&mut self.source)
            .take(BLOCK)
            .read_to_end(&mut self.buffer)?;
        Ok(read > 0)
    }

    /// Consumes `expected` when it comes next.
    fn starts_with(&mut self, expected: &[u8]) -> io::Result<bool> {
        while self.left().len() < expected.len() {
            if !self.more()? {
                return Ok(false);
            }
        }
        let found = self.left().starts_with(expected);
        if found {
            self.consume(expected.len());
        }
        Ok(found)
    }

    /// Goes behind the next `needle` and returns where it starts.
    fn skip_past(&mut self, needle: &Finder<'_>) -> io::Result<Option<u64>> {
        let len = needle.needle().len();
        loop {
            if let Some(at) = needle.find(self.left()) {
                let found = self.offset + at as u64;
                self.consume(at + len);
                return Ok(Some(found));
            }
            // The needle can begin at the end of the block.
            self.consume(self.left().len().saturating_sub(len - 1));
            if !self.more()? {
                return Ok(None);
            }
        }
    }

    /// Returns what comes before the next `needle`, unless that is too long.
    fn take_until(&mut self, needle: &Finder<'_>, limit: usize) -> io::Result<Option<Vec<u8>>> {
        let len = needle.needle().len();
        loop {
            let window = self.left();
            let window = &window[..window.len().min(limit + len)];
            if let Some(at) = needle.find(window) {
                let taken = window[..at].to_vec();
                self.consume(at + len);
                return Ok(Some(taken));
            }
            if window.len() == limit + len || !self.more()? {
                return Ok(None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(body: &[u8]) -> Result<Form, HttpError> {
        parse(&Slice::of(body), "b0")
    }

    #[test]
    fn the_boundary_comes_from_the_content_type() {
        for header in [
            "multipart/form-data; boundary=b0",
            "Multipart/Form-Data;charset=utf-8; Boundary=\"b0\"",
        ] {
            assert_eq!(boundary(header).as_deref(), Some("b0"), "{header}");
        }
        for header in [
            "",
            "multipart/form-data",
            "multipart/form-data; boundary=",
            "multipart/mixed; boundary=b0",
            "application/json; boundary=b0",
        ] {
            assert_eq!(boundary(header), None, "{header}");
        }
    }

    #[test]
    fn a_form_has_files_and_texts() {
        // A file that is longer than a block and has parts of the boundary.
        let mut large = b"\r\n--b".repeat(BLOCK as usize / 3);
        large.extend(b"\r\n--b\r\n");
        let mut body = b"ignored\r\n--b0\r\nContent-Disposition: form-data; name=\"runName\"\r\n\r\n Nightly \r\n\
            --b0  \r\ncontent-disposition: form-data; name=runName\r\n\r\nSecond\r\n\
            --b0\r\nContent-Disposition: form-data; name=\"branch\"\r\n\r\n  \r\n\
            --b0\r\nContent-Disposition: form-data; name=\"file\"; filename=\"\"\r\n\r\n\r\n\
            --b0\r\nContent-Disposition: form-data; name=\"other\"; filename=\"x\"\r\n\r\nx\r\n\
            --b0\r\nContent-Disposition: form-data; name=\"file\"; filename=\"..\\..\\a\\\"b;c.json\"\r\n\
            Content-Type: application/json\r\n\r\n".to_vec();
        body.extend(&large);
        body.extend(b"\r\n--b0\r\nContent-Disposition: form-data; name=\"file\"; \
            filename*=utf-8''%2Fetc%2F%D1%8F.bin\r\nContent-Type: application/x-zip-compressed\r\n\r\n\r\n--b0--\r\nrest");
        let form = read(&body).unwrap();
        assert_eq!(form.fields, json!({"runName": "Nightly"}));
        let [first, second] = &form.files[..] else {
            panic!("{} files", form.files.len());
        };
        assert_eq!(first.name, "a\"b;c.json");
        assert!(!first.is_zip() && first.content.bytes().unwrap() == large);
        assert_eq!(second.name, "я.bin");
        assert!(second.is_zip() && second.content.len() == 0);
        assert!(read(b"--b0--\r\n").unwrap().files.is_empty());
    }

    #[test]
    fn a_damaged_form_is_refused() {
        let part = "--b0\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n";
        for body in [
            String::new(),
            "{}".into(),
            "--b0".into(),
            "--b0\r\n".into(),
            "--b0x\r\n\r\n\r\n--b0--".into(),
            part.into(),
            format!("{part}text"),
            format!("{part}text\r\n--b0"),
            format!("--b0\r\nX: {}\r\n\r\n\r\n--b0--", "x".repeat(MAX_HEADERS)),
        ] {
            let refused = read(body.as_bytes()).err().unwrap();
            assert_eq!(refused.code, "IMPORT_VALIDATION", "{body:.60}");
        }
    }

    #[test]
    fn a_form_has_limits() {
        let text = |length| {
            format!(
                "--b0\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n{}\r\n",
                "x".repeat(length)
            )
        };
        let file =
            "--b0\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n\r\n";
        for (body, allowed) in [
            (text(MAX_FIELD as usize), true),
            (text(MAX_FIELD as usize + 1), false),
            (text(1).repeat(MAX_FIELDS), true),
            (text(1).repeat(MAX_FIELDS + 1), false),
            (file.repeat(MAX_FILES), true),
            (file.repeat(MAX_FILES + 1), false),
        ] {
            let form = read(format!("{body}--b0--").as_bytes());
            assert_eq!(form.is_ok(), allowed);
            if let Err(refused) = form {
                assert_eq!(refused.code, "IMPORT_TOO_LARGE");
            }
        }
    }
}
