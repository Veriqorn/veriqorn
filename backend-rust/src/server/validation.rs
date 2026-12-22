//! Input checks for JSON bodies and query strings.
//!
//! [`check`] collects every problem before it fails, and the `details` it
//! returns have the codes and messages of the shared zod contracts
//! (`packages/contracts`), so clients read them the same way.

use super::error::HttpError;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

pub struct Fields<'a> {
    object: Option<&'a Map<String, Value>>,
    issues: Vec<Value>,
}

/// Reads `value` with `read` and fails with `code` when any field is invalid.
pub fn check<T>(
    value: &Value,
    code: &'static str,
    message: &'static str,
    read: impl FnOnce(&mut Fields<'_>) -> T,
) -> Result<T, HttpError> {
    let mut fields = Fields {
        object: value.as_object(),
        issues: Vec::new(),
    };
    let result = read(&mut fields);
    let mut issues = fields.issues;
    if !value.is_object() {
        issues = vec![issue(
            "invalid_type",
            format!(
                "Invalid input: expected object, received {}",
                type_name(Some(value))
            ),
            "",
        )];
    }
    if issues.is_empty() {
        Ok(result)
    } else {
        Err(HttpError::bad_request(code, message).with_details(Value::Array(issues)))
    }
}

/// Reads the query string as an object of strings. The last duplicate wins.
pub fn query(uri: &axum::http::Uri) -> Value {
    axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri)
        .map(|query| {
            let pairs = query.0.into_iter();
            Value::Object(pairs.map(|(key, value)| (key, value.into())).collect())
        })
        .unwrap_or_else(|_| json!({}))
}

fn issue(code: &str, message: String, path: &str) -> Value {
    json!({"code": code, "message": message, "path": path})
}

fn type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

impl<'a> Fields<'a> {
    fn get(&self, name: &str) -> Option<&'a Value> {
        self.object.and_then(|object| object.get(name))
    }

    pub fn push(&mut self, name: &str, code: &str, message: impl Into<String>) {
        self.issues.push(issue(code, message.into(), name));
    }

    pub fn text<'f>(&'f mut self, name: &'static str) -> Text<'f, 'a> {
        let raw = self.get(name);
        let value = raw.and_then(Value::as_str).map(str::to_owned);
        if raw.is_some() && value.is_none() {
            let received = type_name(raw);
            self.push(
                name,
                "invalid_type",
                format!("Invalid input: expected string, received {received}"),
            );
        }
        Text {
            missing: raw.is_none(),
            fields: self,
            name,
            value,
        }
    }

    pub fn boolean(&mut self, name: &'static str) -> Option<bool> {
        let raw = self.get(name)?;
        if !raw.is_boolean() {
            let received = type_name(Some(raw));
            self.push(
                name,
                "invalid_type",
                format!("Invalid input: expected boolean, received {received}"),
            );
        }
        raw.as_bool()
    }

    /// A query flag: `1/true/yes/on/force` or `0/false/no/off`.
    pub fn query_flag(&mut self, name: &'static str) -> Option<bool> {
        let raw = self.get(name)?.as_str()?;
        let value = raw.trim().to_lowercase();
        if ["1", "true", "yes", "on", "force"].contains(&value.as_str()) {
            return Some(true);
        }
        if !["0", "false", "no", "off"].contains(&value.as_str()) {
            self.push(
                name,
                "invalid_type",
                "Invalid input: expected boolean, received string",
            );
        }
        Some(false)
    }

    pub fn one_of(&mut self, name: &'static str, options: &[&'static str]) -> Option<&'static str> {
        let raw = self.get(name)?;
        let found = options.iter().find(|option| raw.as_str() == Some(option));
        if found.is_none() {
            self.push(name, "invalid_value", expected_options(options));
        }
        found.copied()
    }

    pub fn required_one_of(
        &mut self,
        name: &'static str,
        options: &[&'static str],
    ) -> &'static str {
        if self.get(name).is_none() {
            self.push(name, "invalid_value", expected_options(options));
        }
        self.one_of(name, options).unwrap_or_default()
    }

    /// A positive integer given as a number or as a numeric string.
    pub fn positive_integer(&mut self, name: &'static str) -> Option<i64> {
        let raw = self.get(name)?;
        let number = match raw {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|number| number.is_finite());
        match number {
            None => self.push(
                name,
                "invalid_type",
                "Invalid input: expected number, received NaN",
            ),
            Some(number) if number.fract() != 0.0 => self.push(
                name,
                "invalid_type",
                "Invalid input: expected int, received number",
            ),
            Some(number) if number <= 0.0 => {
                self.push(name, "too_small", "Too small: expected number to be >0")
            }
            // The cast saturates, and no row has an id that large.
            Some(number) => return Some(number as i64),
        }
        None
    }

    pub fn required_positive_integer(&mut self, name: &'static str) -> i64 {
        if self.get(name).is_none() {
            self.push(
                name,
                "invalid_type",
                "Invalid input: expected number, received NaN",
            );
        }
        self.positive_integer(name).unwrap_or_default()
    }

    pub fn nonnegative_integer(&mut self, name: &str, required: bool) -> Option<Value> {
        let raw = self.get(name);
        if raw.is_none() && !required {
            return None;
        }
        match raw.and_then(Value::as_f64) {
            Some(number) if number.is_finite() && number.fract() == 0.0 && number >= 0.0 => {
                return raw.cloned();
            }
            Some(number) if number.is_finite() && number.fract() == 0.0 => {
                self.push(name, "too_small", "Too small: expected number to be >=0");
            }
            _ => {
                let received = type_name(raw);
                let expected = if received == "number" {
                    "int"
                } else {
                    "number"
                };
                self.push(
                    name,
                    "invalid_type",
                    format!("Invalid input: expected {expected}, received {received}"),
                );
            }
        }
        None
    }

    pub fn array(&mut self, name: &str) -> Option<&'a [Value]> {
        self.container(name, "array", |value| value.as_array().map(Vec::as_slice))
    }

    /// A list of texts, trimmed. None of them may be empty.
    pub fn texts(&mut self, name: &str) -> Option<Vec<String>> {
        let items = self.array(name)?;
        let mut texts = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let path = format!("{name}.{index}");
            let Some(text) = item.as_str().map(str::trim) else {
                let received = type_name(Some(item));
                let message = format!("Invalid input: expected string, received {received}");
                self.push(&path, "invalid_type", message);
                continue;
            };
            if text.is_empty() {
                let message = "Too small: expected string to have >=1 characters";
                self.push(&path, "too_small", message);
            } else if text.contains('\0') {
                let message = "Invalid string: must not contain null characters";
                self.push(&path, "invalid_format", message);
            }
            texts.push(text.to_owned());
        }
        Some(texts)
    }

    pub fn object(&mut self, name: &str) -> Option<&'a Map<String, Value>> {
        self.container(name, "object", Value::as_object)
    }

    fn container<T: ?Sized>(
        &mut self,
        name: &str,
        kind: &str,
        convert: impl FnOnce(&'a Value) -> Option<&'a T>,
    ) -> Option<&'a T> {
        let raw = self.get(name)?;
        let value = convert(raw);
        if value.is_none() {
            let received = type_name(Some(raw));
            self.push(
                name,
                "invalid_type",
                format!("Invalid input: expected {kind}, received {received}"),
            );
        }
        value
    }

    pub fn nested<T>(&mut self, path: &str, result: Result<T, HttpError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                if let Some(Value::Array(issues)) = error.details {
                    self.issues.extend(issues.into_iter().map(|mut issue| {
                        let field = issue["path"].as_str().unwrap_or_default();
                        issue["path"] = if field.is_empty() {
                            json!(path)
                        } else {
                            json!(format!("{path}.{field}"))
                        };
                        issue
                    }));
                }
                None
            }
        }
    }
}

fn expected_options(options: &[&str]) -> String {
    let options: Vec<String> = options
        .iter()
        .map(|option| format!("\"{option}\""))
        .collect();
    format!("Invalid option: expected one of {}", options.join("|"))
}

/// Checks on one string field. Finish with [`Text::required`] or [`Text::optional`].
pub struct Text<'f, 'a> {
    fields: &'f mut Fields<'a>,
    name: &'static str,
    value: Option<String>,
    missing: bool,
}

impl Text<'_, '_> {
    pub fn trim(mut self) -> Self {
        self.value = self.value.map(|value| value.trim().to_owned());
        self
    }

    pub fn test(
        self,
        valid: impl Fn(&str) -> bool,
        code: &str,
        message: impl Into<String>,
    ) -> Self {
        if self.value.as_deref().is_some_and(|value| !valid(value)) {
            self.fields.push(self.name, code, message);
        }
        self
    }

    pub fn min(self, length: usize) -> Self {
        self.test(
            |value| utf16_length(value) >= length,
            "too_small",
            format!("Too small: expected string to have >={length} characters"),
        )
    }

    pub fn max(self, length: usize) -> Self {
        self.test(
            |value| utf16_length(value) <= length,
            "too_big",
            format!("Too big: expected string to have <={length} characters"),
        )
    }

    /// The limit of a `varchar(n)` column, which counts characters.
    pub fn column(self, length: usize) -> Self {
        self.test(
            |value| value.chars().count() <= length,
            "too_big",
            format!("Too big: expected string to have <={length} characters"),
        )
        .storable()
    }

    /// PostgreSQL text cannot hold NUL.
    pub fn storable(self) -> Self {
        self.test(
            |value| !value.contains('\0'),
            "invalid_format",
            "Invalid string: must not contain null characters",
        )
    }

    pub fn email(self) -> Self {
        self.test(is_email, "invalid_format", "Invalid email address")
    }

    pub fn date_time(self) -> Self {
        self.test(
            |value| parse_date_time(value).is_some(),
            "invalid_format",
            "Invalid ISO datetime",
        )
    }

    pub fn password_classes(self) -> Self {
        self.test(
            has_password_classes,
            "custom",
            "Password must contain at least three character classes",
        )
    }

    pub fn required(self) -> String {
        if self.missing {
            self.fields.push(
                self.name,
                "invalid_type",
                "Invalid input: expected string, received undefined",
            );
        }
        self.value.unwrap_or_default()
    }

    pub fn optional(self) -> Option<String> {
        self.value
    }
}

/// JavaScript string length, which the public limits are defined in.
fn utf16_length(value: &str) -> usize {
    value.encode_utf16().count()
}

fn has_password_classes(value: &str) -> bool {
    let classes: [fn(char) -> bool; 4] = [
        |c| c.is_ascii_lowercase(),
        |c| c.is_ascii_uppercase(),
        |c| c.is_ascii_digit(),
        |c| !c.is_ascii_alphanumeric(),
    ];
    classes
        .iter()
        .filter(|class| value.chars().any(**class))
        .count()
        >= 3
}

pub fn is_strong_password(value: &str) -> bool {
    (12..=128).contains(&utf16_length(value)) && has_password_classes(value)
}

/// The address syntax of the zod `email()` check.
pub fn is_email(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    let local_valid = !local.starts_with('.')
        && !local.contains("..")
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_'+-.".contains(c))
        && local
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric() || "_+-".contains(c));
    let labels: Vec<&str> = domain.split('.').collect();
    let (Some(top), true) = (labels.last(), labels.len() > 1) else {
        return false;
    };
    local_valid
        && top.len() >= 2
        && top.chars().all(|c| c.is_ascii_alphabetic())
        && labels[..labels.len() - 1].iter().all(|label| {
            label.starts_with(|c: char| c.is_ascii_alphanumeric())
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Parses an ISO 8601 UTC time such as `2026-01-02T03:04:05.678Z`. Seconds may
/// be left out; an offset is not accepted.
pub fn parse_date_time(value: &str) -> Option<DateTime<Utc>> {
    let body = value.strip_suffix('Z')?;
    // chrono is lenient about digits, the contract is not.
    let shape = b"0000-00-00T00:00:00";
    let bytes = body.as_bytes();
    let fixed = bytes.len().min(shape.len());
    let well_formed = (fixed == 16 || fixed == 19)
        && bytes[..fixed].iter().zip(shape).all(|(byte, expected)| {
            if *expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == expected
            }
        })
        && match bytes.get(19..) {
            None | Some([]) => true,
            Some([b'.', fraction @ ..]) => {
                !fraction.is_empty() && fraction.iter().all(u8::is_ascii_digit)
            }
            Some(_) => false,
        };
    if !well_formed {
        return None;
    }
    let seconds = if fixed == 16 { ":00" } else { "" };
    format!("{body}{seconds}Z").parse().ok()
}

/// The form that database functions take, cut to milliseconds as in JavaScript.
pub fn to_iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Reads a path parameter that is the integer key of a row. A number that no row
/// can have is `missing`, anything else is `invalid`.
pub fn row_id(
    value: &str,
    invalid: impl FnOnce() -> HttpError,
    missing: impl FnOnce() -> HttpError,
) -> Result<i32, HttpError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    if value.bytes().all(|byte| byte == b'0') {
        return Err(invalid());
    }
    value.parse().map_err(|_| missing())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn details(result: Result<(), HttpError>) -> Vec<(String, String)> {
        let details = result.unwrap_err().details.unwrap();
        details
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| {
                let text = |key: &str| issue[key].as_str().unwrap().to_owned();
                (text("path"), text("message"))
            })
            .collect()
    }

    #[test]
    fn every_problem_is_reported_in_contract_words() {
        let read = |value: Value| {
            check(&value, "CODE", "message", |fields| {
                fields.text("email").email().required();
                fields.text("name").trim().min(1).optional();
                fields.boolean("flag");
                fields.required_one_of("role", &["owner", "viewer"]);
                fields.required_positive_integer("userId");
            })
        };
        let pair = |path: &str, message: &str| (path.to_owned(), message.to_owned());
        assert_eq!(
            details(read(
                json!({"name": " ", "flag": "x", "role": "boss", "userId": "x"})
            )),
            [
                pair(
                    "email",
                    "Invalid input: expected string, received undefined"
                ),
                pair("name", "Too small: expected string to have >=1 characters"),
                pair("flag", "Invalid input: expected boolean, received string"),
                pair(
                    "role",
                    "Invalid option: expected one of \"owner\"|\"viewer\""
                ),
                pair("userId", "Invalid input: expected number, received NaN"),
            ]
        );
        assert_eq!(
            details(read(Value::Null)),
            [pair("", "Invalid input: expected object, received null")]
        );
        assert!(read(json!({"email": "a@b.co", "role": "owner", "userId": "7"})).is_ok());
    }

    #[test]
    fn a_problem_in_a_list_names_its_place() {
        let read = |tags: Value| {
            check(&json!({"tags": tags}), "CODE", "message", |fields| {
                fields.texts("tags")
            })
        };
        assert_eq!(read(json!([" a ", "b"])).unwrap().unwrap(), ["a", "b"]);
        let pair = |path: &str, message: &str| (path.to_owned(), message.to_owned());
        assert_eq!(
            details(read(json!(["a", " ", 7])).map(drop)),
            [
                pair(
                    "tags.1",
                    "Too small: expected string to have >=1 characters"
                ),
                pair("tags.2", "Invalid input: expected string, received number"),
            ]
        );
        assert_eq!(
            details(read(json!("a")).map(drop)),
            [pair(
                "tags",
                "Invalid input: expected array, received string"
            )]
        );
    }

    #[test]
    fn email_syntax_follows_the_contract() {
        for valid in ["admin@example.test", "a.b+c'd@sub-1.example.co", "_@x.yz"] {
            assert!(is_email(valid), "{valid}");
        }
        for invalid in [
            "x",
            "@x.yz",
            "a@",
            "a@b",
            "a@b.c",
            "a.@b.co",
            ".a@b.co",
            "a..b@c.de",
            "a b@c.de",
            "a@b@c.de",
            "a@-b.co",
            "a@b..co",
            "a@b.c0",
            "",
        ] {
            assert!(!is_email(invalid), "{invalid}");
        }
    }

    #[test]
    fn passwords_need_length_and_three_classes() {
        assert!(is_strong_password("Synthetic-Pass"));
        assert!(!is_strong_password("Short-1"));
        assert!(!is_strong_password("onlylowercaseletters"));
        assert!(!is_strong_password(&format!("Aa1-{}", "x".repeat(125))));
        // Length counts UTF-16 units, as in the browser.
        assert!(is_strong_password("Aa1😀😀😀😀😀"));
    }

    #[test]
    fn date_times_are_strict_utc() {
        for valid in [
            "2026-01-02T03:04Z",
            "2026-01-02T03:04:05Z",
            "2026-01-02T03:04:05.123456Z",
        ] {
            assert!(parse_date_time(valid).is_some(), "{valid}");
        }
        for invalid in [
            "2026-01-02",
            "2026-01-02T03:04:05",
            "2026-01-02T03:04:05+01:00",
            "2026-02-30T03:04:05Z",
            "2026-01-02 03:04:05Z",
            "2026-01-02T03:04:05.Z",
            "2026-1-02T03:04:05Z",
        ] {
            assert!(parse_date_time(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn row_ids_are_plain_positive_integers() {
        let read = |value| {
            row_id(
                value,
                || HttpError::bad_request("INVALID", ""),
                || HttpError::not_found("MISSING", ""),
            )
            .map_err(|error| error.code)
        };
        assert_eq!(read("12"), Ok(12));
        assert_eq!(read("99999999999"), Err("MISSING"));
        for invalid in ["", "0", "-1", "+1", "12abc", "1.5"] {
            assert_eq!(read(invalid), Err("INVALID"), "{invalid}");
        }
    }
}
