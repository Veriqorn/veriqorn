//! Tells whether an import brings the tests of another one.
//!
//! A client that repeats an import often runs its tests again for that. Then a
//! flaky test has another number of results, and some parameters have new values:
//! a time, a port, a seed. So the number does not count, and neither do the values
//! that are new each time. All the other parameters do: the report of another
//! browser is not the same, although it names the same tests.

use super::allure::{Checksum, Place, checksum};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The start of a checksum: a test with the parameters that last.
type Test = [u8; 16];
/// The start of a checksum of all parameters.
type Parameters = [u8; 8];
const ENTRY: usize = size_of::<Test>() + size_of::<Parameters>();

/// The tests of a report.
#[derive(Debug, Default, PartialEq)]
pub struct Tests(BTreeMap<Test, BTreeSet<Parameters>>);

fn start<const LENGTH: usize>(checksum: &[u8]) -> [u8; LENGTH] {
    let mut start = [0; LENGTH];
    start.copy_from_slice(&checksum[..LENGTH]);
    start
}

impl Tests {
    pub fn add(&mut self, name: &Checksum, place: &Place, parameters: Option<&Value>) {
        let test = place.test(name, &checksum(&lasting(parameters)));
        let all = self.0.entry(start(&test)).or_default();
        all.insert(start(place.parameters()));
    }

    /// Whether these tests make good for the `lost` ones. With `only`, there may be
    /// no others: then it is another import.
    pub fn make_good(&self, lost: &Self, only: bool) -> bool {
        // When some of the values are the same, they are cases of the test and not
        // new each time. Then none may be missing.
        let has = |(test, lost): (&Test, &BTreeSet<Parameters>)| {
            let new = self.0.get(test);
            new.is_some_and(|new| lost.is_subset(new) || lost.is_disjoint(new))
        };
        lost.0.iter().all(has) && (!only || self.0.len() == lost.0.len())
    }

    /// For the database.
    pub fn encode(&self) -> String {
        let mut bytes = Vec::new();
        for (test, all) in &self.0 {
            for parameters in all {
                bytes.extend_from_slice(test);
                bytes.extend_from_slice(parameters);
            }
        }
        STANDARD_NO_PAD.encode(bytes)
    }

    /// `None` when another version has written it.
    pub fn decode(text: &str) -> Option<Self> {
        let bytes = STANDARD_NO_PAD.decode(text).ok()?;
        let (entries, rest) = bytes.as_chunks::<ENTRY>();
        if entries.is_empty() || !rest.is_empty() {
            return None;
        }
        let mut tests = Self::default();
        for entry in entries {
            let (test, parameters) = entry.split_at(size_of::<Test>());
            let all = tests.0.entry(start(test)).or_default();
            all.insert(start(parameters));
        }
        Some(tests)
    }
}

/// The parameters without what is new each time.
fn lasting(parameters: Option<&Value>) -> String {
    let mut lasting = Vec::new();
    let mut add = |name: &str, value: &Value| {
        let value = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        // What is new each time is counted, measured or random, so it has a
        // digit. `morning` and `evening` are cases of a test.
        let new = is_new_each_time(name) && value.contains(|c: char| c.is_ascii_digit());
        let value = if new {
            NEW.to_owned()
        } else {
            without_new(name, &value)
        };
        lasting.push((name.to_owned(), value));
    };
    match parameters {
        Some(Value::Array(list)) => {
            for parameter in list {
                // The report itself says that it does not tell tests apart.
                if parameter["excluded"] == true {
                    continue;
                }
                match parameter["name"].as_str() {
                    Some(name) => add(name, &parameter["value"]),
                    None => add("", parameter),
                }
            }
        }
        Some(Value::Object(map)) => map.iter().for_each(|(name, value)| add(name, value)),
        Some(other) => add("", other),
        None => {}
    }
    lasting.sort();
    format!("{lasting:?}")
}

/// Stands for a value that is new each time.
const NEW: &str = "\0";

/// The last word of a name whose value is new each time, when it is a number.
const NEW_WORDS: &[&str] = &[
    "attempt",
    "datetime",
    "duration",
    "guid",
    "nonce",
    "now",
    "pid",
    "port",
    "random",
    "retry",
    "seed",
    "time",
    "timestamp",
    "uuid",
    "worker",
];
/// What an `id` or a `number` belongs to when it is new each time.
const NEW_IDS: &[&str] = &[
    "build",
    "correlation",
    "job",
    "order",
    "process",
    "request",
    "run",
    "session",
    "span",
    "thread",
    "trace",
    "transaction",
    "worker",
];
/// The same tests are run for several of these, so their values always count.
const LASTING_WORDS: &[&str] = &[
    "account",
    "browser",
    "client",
    "company",
    "customer",
    "device",
    "env",
    "environment",
    "locale",
    "organization",
    "platform",
    "project",
    "region",
    "shop",
    "store",
    "tenant",
];

/// The words of a name in lower case: `buildId`, `build_id` and `Build ID` have two.
fn words(name: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut was_lower = false;
    for character in name.chars() {
        if !character.is_alphanumeric() || was_lower && character.is_uppercase() {
            words.push(String::new());
        }
        was_lower = character.is_lowercase();
        if character.is_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.extend(character.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    words
}

fn is_lasting(words: &[String]) -> bool {
    words
        .iter()
        .any(|word| LASTING_WORDS.contains(&word.as_str()))
}

fn is_new_each_time(name: &str) -> bool {
    let words = words(name);
    if is_lasting(&words) {
        return false;
    }
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        [.., owner, "id" | "number"] => NEW_IDS.contains(owner),
        [.., last] => NEW_WORDS.contains(last),
        [] => false,
    }
}

/// Replaces what looks like a time, a random id or the port of a local server.
fn without_new(name: &str, value: &str) -> String {
    if is_lasting(&words(name)) {
        return value.to_owned();
    }
    let mut lasting = String::new();
    let mut rest = value;
    let mut previous = ' ';
    while let Some(character) = rest.chars().next() {
        let local = ["localhost:", "127.0.0.1:", "[::1]:", "0.0.0.0:"];
        let host = local.iter().find(|host| rest.starts_with(*host));
        if let Some(host) = host {
            let port = digits(&rest[host.len()..]);
            if port > 0 {
                lasting.push_str(host);
                lasting.push_str(NEW);
                rest = &rest[host.len() + port..];
                previous = '0';
                continue;
            }
        }
        let new = if previous.is_ascii_alphanumeric() {
            0
        } else {
            uuid(rest).max(time(rest)).max(long_hex(rest))
        };
        let new = if previous.is_ascii_digit() {
            new
        } else {
            new.max(epoch(rest))
        };
        if new > 0 {
            lasting.push_str(NEW);
        } else {
            lasting.push(character);
        }
        let length = if new > 0 { new } else { character.len_utf8() };
        previous = rest[..length].chars().next_back().unwrap_or(' ');
        rest = &rest[length..];
    }
    lasting
}

/// The number of digits at the start.
fn digits(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

/// The length of a text of this form at the start, or 0. In a form `0` is a digit
/// and `x` a digit of a hexadecimal number.
fn form(text: &str, form: &str) -> usize {
    let text = text.as_bytes();
    let fits = text.len() >= form.len()
        && form.bytes().zip(text).all(|(form, byte)| match form {
            b'0' => byte.is_ascii_digit(),
            b'x' => byte.is_ascii_hexdigit(),
            other => *byte == other,
        });
    if fits { form.len() } else { 0 }
}

/// Nothing of the word goes on after the length.
fn whole(text: &str, length: usize) -> usize {
    let next = text[length..].chars().next();
    if next.is_some_and(char::is_alphanumeric) {
        0
    } else {
        length
    }
}

fn uuid(text: &str) -> usize {
    whole(text, form(text, "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"))
}

/// A date with a time. A date alone is often a case of a test.
fn time(text: &str) -> usize {
    let start = form(text, "0000-00-00T00:00").max(form(text, "0000-00-00 00:00"));
    let start = start.max(form(text, "0000-00-00_00-00"));
    if start == 0 {
        return 0;
    }
    let more = |c: char| c.is_ascii_digit() || ":.,-+Z".contains(c);
    let rest = &text[start..];
    start + rest.find(|c| !more(c)).unwrap_or(rest.len())
}

/// Seconds, milliseconds, microseconds or nanoseconds since 1970, from 2015 to 2036.
fn epoch(text: &str) -> usize {
    let length = digits(text);
    let year = text.get(..2).and_then(|start| start.parse::<u8>().ok());
    let is_now = year.is_some_and(|start| (14..=20).contains(&start));
    if matches!(length, 10 | 13 | 16 | 19) && is_now {
        length
    } else {
        0
    }
}

/// A random number or a checksum: letters and digits, at least 16.
fn long_hex(text: &str) -> usize {
    let length = text.bytes().take_while(u8::is_ascii_hexdigit).count();
    let word = &text[..length];
    let mixed = word.contains(|c: char| c.is_ascii_digit())
        && word.contains(|c: char| c.is_ascii_alphabetic());
    if length >= 16 && mixed {
        whole(text, length)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tests(parameters: &[Value]) -> Tests {
        let mut tests = Tests::default();
        for parameters in parameters {
            let place = Place::stored(None, Some(parameters));
            tests.add(&checksum("pays"), &place, Some(parameters));
        }
        tests
    }

    #[test]
    fn values_that_are_new_each_time_do_not_count() {
        for (name, old, new) in [
            (
                "started",
                "2026-01-02T03:04:05.678Z",
                "2026-01-02T03:09:41+02:00",
            ),
            (
                "file",
                "shot-2026-01-02_03-04-05.png",
                "shot-2026-01-02_03-05-00.png",
            ),
            (
                "id",
                "0190a1b2-0000-7000-8000-00000000000a",
                "0190a1b2-0000-7000-8000-00000000000B",
            ),
            (
                "email",
                "user1767323045678@example.test",
                "user1767323099999@example.test",
            ),
            ("hash", "a94a8fe5ccb19ba6", "0f1e2d3c4b5a6978"),
            (
                "url",
                "http://localhost:41234/cart",
                "http://localhost:9/cart",
            ),
            ("seed", "7", "12"),
            ("Build ID", "7", "8"),
            ("buildNumber", "7", "8"),
        ] {
            let of = |value: &str| tests(&[json!([{"name": name, "value": value}])]);
            assert!(of(new).make_good(&of(old), true), "{name}");
        }
        let of = |value: u32| tests(&[json!([{"name": "x", "value": value, "excluded": true}])]);
        assert!(of(1).make_good(&of(2), true));
        assert!(tests(&[json!({"seed": 1})]).make_good(&tests(&[json!({"seed": 2})]), true));
    }

    #[test]
    fn every_other_value_counts() {
        for (name, old, new) in [
            ("browser", "chromium", "firefox"),
            ("node", "18", "20"),
            ("day", "2026-01-01", "2026-01-02"),
            (
                "url",
                "https://a.example.test:8443/",
                "https://b.example.test:8443/",
            ),
            (
                "url",
                "http://localhost:41234/cart",
                "http://localhost:41234/order",
            ),
            (
                "email",
                "a1767323045678@example.test",
                "b1767323045678@example.test",
            ),
            ("phone", "4915100000001", "4915100000002"),
            ("time", "morning", "evening"),
            ("Retry", "enabled", "disabled"),
            ("userId", "1", "2"),
            ("timeZone", "UTC", "CET"),
            (
                "tenantId",
                "0190a1b2-0000-7000-8000-00000000000a",
                "0190a1b2-0000-7000-8000-00000000000b",
            ),
        ] {
            let of = |value: &str| tests(&[json!([{"name": name, "value": value}])]);
            assert!(!of(new).make_good(&of(old), false), "{name}");
        }
    }

    #[test]
    fn cases_with_the_same_values_must_all_be_there() {
        let seeds = |seeds: &[u32]| {
            let seeds = seeds
                .iter()
                .map(|seed| json!([{"name": "seed", "value": seed}]));
            tests(&seeds.collect::<Vec<_>>())
        };
        assert!(seeds(&[1, 2]).make_good(&seeds(&[1, 2]), true));
        assert!(seeds(&[1, 2, 3]).make_good(&seeds(&[1, 2]), true));
        assert!(!seeds(&[1]).make_good(&seeds(&[1, 2]), true));
        assert!(seeds(&[3]).make_good(&seeds(&[1, 2]), true));
        assert!(!Tests::default().make_good(&seeds(&[1]), false));

        let more = tests(&[json!([]), json!([{"name": "browser", "value": "x"}])]);
        assert!(more.make_good(&tests(&[json!([])]), false));
        assert!(!more.make_good(&tests(&[json!([])]), true));

        let stored = seeds(&[1, 2]);
        assert_eq!(Tests::decode(&stored.encode()), Some(stored));
        assert_eq!(Tests::decode(""), None);
        // The version before has written one checksum. It fits to nothing.
        let old = Tests::decode(&"0123456789abcdef".repeat(4));
        assert!(old.is_none_or(|old| !seeds(&[1]).make_good(&old, false)));
    }
}
