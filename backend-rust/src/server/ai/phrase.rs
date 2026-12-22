//! Puts a text of a report into the query of a connector.
//!
//! A person who imports results chooses these texts, and the connectors serve all
//! projects. So a text may only be what the service looks for. It goes out as one
//! phrase in double quotes, where Sentry, Kibana (KQL and Lucene) and Grafana
//! (LogQL and PromQL) know no operators.

use url::{Url, form_urlencoded};

/// The longest text, in characters.
const LONGEST: usize = 200;

/// What a connector is asked about.
#[derive(Clone, Debug)]
pub struct Subject {
    test_name: String,
    message: String,
}

impl Subject {
    /// The name of the test, and the first line of the message of its failure.
    /// `None` when there is nothing to look for.
    pub fn new(test_name: &str, message: &str) -> Option<Self> {
        let line = |text: &str| {
            without_codes(text)
                .lines()
                .map(shortened)
                .find(|line| !line.is_empty())
        };
        let message = line(message).or_else(|| line(test_name))?;
        Some(Self {
            test_name: line(test_name).unwrap_or_else(|| message.clone()),
            message,
        })
    }

    fn of(&self, placeholder: &str) -> &str {
        if placeholder == TEST_NAME {
            &self.test_name
        } else {
            &self.message
        }
    }
}

/// Removes the color codes of a terminal.
fn without_codes(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            characters.find(char::is_ascii_alphabetic);
        } else {
            clean.push(character);
        }
    }
    clean
}

/// One space between the words, and whole words up to the limit.
fn shortened(line: &str) -> String {
    let words = line.split(|c: char| c.is_whitespace() || c.is_control());
    let mut short = String::new();
    let mut length = 0;
    for word in words.filter(|word| !word.is_empty()) {
        length += word.chars().count() + 1;
        if length > LONGEST + 1 {
            if short.is_empty() {
                short = word.chars().take(LONGEST).collect();
            }
            break;
        }
        if !short.is_empty() {
            short.push(' ');
        }
        short.push_str(word);
    }
    short
}

const QUERY: &str = "{query}";
const TEST_NAME: &str = "{testName}";

const NO_ADDRESS: &str = "has an address that is not valid";
const NO_PHRASE: &str = "has {query} or {testName} in a place where the text would not be a phrase";

/// The text for the inside of double quotes.
fn escaped(kind: &str, text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match (kind, character) {
            // Sentry has no code for a backslash. In front of a quote it would
            // change the end of the phrase.
            ("sentry", '\\') => escaped.push(' '),
            ("sentry", '*' | '"') | (_, '\\' | '"') => escaped.extend(['\\', character]),
            _ => escaped.push(character),
        }
    }
    escaped
}

/// A part of a template that is no space and no comment.
#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    /// A text in quotes, or a placeholder.
    Text,
    Word(&'a str),
    Sign(&'a str),
}

use Token::{Sign, Text, Word};

impl Token<'_> {
    fn is_word_of(&self, words: &[&str]) -> bool {
        matches!(self, Word(word) if words.iter().any(|known| word.eq_ignore_ascii_case(known)))
    }
}

/// Words that join conditions, or that stand in front of a list of values. Any
/// other word in front of a bracket is a function.
const JOINS: &[&str] = &["and", "or", "not", "in", "where"];
/// Operators of LogQL, ES|QL and SQL that take a pattern.
const PATTERN_WORDS: &[&str] = &[
    "dissect",
    "glob",
    "grok",
    "ilike",
    "like",
    "line_format",
    "match",
    "matches",
    "pattern",
    "regex",
    "regexp",
    "rlike",
    "similar",
];
/// Stages of a pipeline in which every text is a pattern or an expression.
const PATTERN_STAGES: &[&str] = &[
    "dissect",
    "grok",
    "json",
    "label_format",
    "line_format",
    "logfmt",
    "pattern",
    "regexp",
];

/// Whether a text after these tokens is a regular expression or another kind of
/// pattern. The operator can be far in front of it: `|~ "error" or "{query}"`. A
/// function can take anything, so its arguments count as patterns too.
fn takes_pattern(mut before: &[Token]) -> bool {
    // An operator takes all the texts that are joined.
    while let [rest @ .., Text]
    | [
        rest @ ..,
        Text,
        Word("and" | "or" | "AND" | "OR") | Sign("||" | "&&" | "+"),
    ] = before
    {
        before = rest;
    }
    if stage(before).is_some_and(|word| word.is_word_of(PATTERN_STAGES)) {
        return true;
    }
    let Some(last) = before.last() else {
        return false;
    };
    if last.is_word_of(JOINS) || matches!(last, Sign("(" | "," | "||" | "&&")) {
        let Some(open) = opening(before).filter(|open| before[*open] == Sign("(")) else {
            return false;
        };
        let function =
            matches!(before[..open].last(), Some(word @ Word(_)) if !word.is_word_of(JOINS));
        return function || takes_pattern(&before[..open]);
    }
    let is_operator = |token: &&Token| matches!(token, Sign(sign) if !matches!(*sign, "(" | ")" | "[" | "]" | "{" | "}" | ","));
    let operator: Vec<_> = before.iter().rev().take_while(is_operator).collect();
    match operator.as_slice() {
        [] => {
            let mut words = before.iter().rev().take(2);
            words.any(|word| word.is_word_of(PATTERN_WORDS))
        }
        [Sign(">"), Sign("|" | "!"), ..] => true,
        signs => signs.contains(&&Sign("~")),
    }
}

/// The position of the bracket that is open after these tokens.
fn opening(tokens: &[Token]) -> Option<usize> {
    let mut closed = 0;
    tokens.iter().rposition(|token| match token {
        Sign(")" | "]" | "}") => {
            closed += 1;
            false
        }
        Sign("(" | "[" | "{") if closed > 0 => {
            closed -= 1;
            false
        }
        Sign("(" | "[" | "{") => true,
        _ => false,
    })
}

/// What the current stage of a pipeline starts with. A line filter such as `!=`
/// needs no `|` in front of it.
fn stage<'a>(tokens: &'a [Token<'a>]) -> Option<&'a Token<'a>> {
    let mut closed = 0;
    let start = tokens.iter().rposition(|token| {
        match token {
            Sign(")" | "]" | "}") => closed += 1,
            Sign("(" | "[" | "{") if closed > 0 => closed -= 1,
            Sign("|" | "!") => return closed == 0,
            _ => {}
        }
        false
    })?;
    tokens.get(start + 1)
}

/// Whether a comment starts here. For another reader of the template the quotes in
/// it would not count.
fn is_comment(kind: &str, first: Option<Token>, rest: &str) -> bool {
    let is_esql = || {
        first.is_some_and(|word| word.is_word_of(&["from", "row", "show", "ts"]))
            && (rest.starts_with("//") || rest.starts_with("/*"))
    };
    match kind {
        "grafana" => {
            let flags = ["--strict", "--keep-empty"];
            ["#", "//", "/*"]
                .iter()
                .any(|start| rest.starts_with(start))
                || rest.starts_with("--") && !flags.iter().any(|flag| rest.starts_with(flag))
        }
        "kibana" => is_esql(),
        _ => false,
    }
}

/// Whether a `/` after these tokens starts a regular expression. Lucene reads every
/// word between slashes as one. For Grafana it can be a division too.
fn starts_expression(kind: &str, tokens: &[Token]) -> bool {
    match (kind, tokens.last()) {
        ("kibana", _) | ("grafana", None) => true,
        ("grafana", Some(word @ Word(_))) => {
            word.is_word_of(&["and", "by", "from", "or", "select", "where"])
        }
        ("grafana", Some(Sign(sign))) => !matches!(*sign, ")" | "]" | "}"),
        _ => false,
    }
}

/// The length of the word at the start of a text, or 0.
fn word_length(text: &str) -> usize {
    let is_part = |c: char| c.is_alphanumeric() || "_.@$".contains(c);
    text.find(|c| !is_part(c)).unwrap_or(text.len())
}

/// Replaces the placeholders in a query. It is an error when a connector would read
/// a text there as something else than a phrase: in single quotes, backticks, a
/// regular expression or another pattern, or in a query inside JSON.
pub fn fill(kind: &str, template: &str, subject: &Subject) -> Result<String, &'static str> {
    let is_json = || {
        let start = template.trim_start();
        let object = start.strip_prefix('{').map(str::trim_start);
        start.starts_with('[') || object.is_some_and(|object| object.starts_with('"'))
    };
    let mut filled = String::new();
    // What is in front of the current place. While a quote is open, what is in
    // front of that.
    let mut tokens = Vec::new();
    let mut open: Option<char> = None;
    let mut nested = false;
    let mut slashed = false;
    // Readers of the template can differ about where the quotes are.
    let mut unclear = false;
    let mut has_text = false;
    let mut rest = template;
    while let Some(character) = rest.chars().next() {
        let placeholder = [QUERY, TEST_NAME]
            .into_iter()
            .find(|name| rest.starts_with(name));
        if let Some(placeholder) = placeholder {
            let is_pattern = if kind == "sentry" {
                tokens.last() == Some(&Sign("~"))
            } else {
                takes_pattern(&tokens)
            };
            if is_json() || nested || slashed || unclear || is_pattern {
                return Err(NO_PHRASE);
            }
            let text = escaped(kind, subject.of(placeholder));
            match open {
                None => {
                    filled.extend(["\"", &text, "\""]);
                    tokens.push(Text);
                }
                Some('"') => filled.push_str(&text),
                Some(_) => return Err(NO_PHRASE),
            }
            has_text = true;
            rest = &rest[placeholder.len()..];
            continue;
        }
        let mut length = character.len_utf8();
        match (open, character) {
            (None | Some('"' | '\''), '\\') => {
                let next = rest[1..].chars().next();
                nested |= open.is_some() && next == Some('"');
                length += next.map_or(0, char::len_utf8);
                if open.is_none() {
                    tokens.push(Word(&rest[..length]));
                }
            }
            (Some(quote), _) if quote == character => {
                (open, nested) = (None, false);
                tokens.push(Text);
            }
            (Some(_), _) => {}
            (None, '"' | '\'' | '`') => {
                open = Some(character);
                unclear |= slashed;
            }
            (None, _) if character.is_whitespace() => {}
            (None, _) => {
                unclear |= is_comment(kind, tokens.first().copied(), rest);
                if character == '/' && (slashed || starts_expression(kind, &tokens)) {
                    slashed = !slashed;
                }
                let pair = ["||", "&&"].iter().any(|pair| rest.starts_with(pair));
                let word = word_length(rest);
                tokens.push(if word > 0 {
                    length = word;
                    Word(&rest[..length])
                } else {
                    length += usize::from(pair);
                    Sign(&rest[..length])
                });
            }
        }
        filled.push_str(&rest[..length]);
        rest = &rest[length..];
    }
    if has_text && open.is_some() {
        return Err(NO_PHRASE);
    }
    Ok(filled)
}

/// Replaces the placeholders in an address. In the path a text is a phrase too, so
/// it is never `..`.
pub fn fill_address(kind: &str, address: &str, subject: &Subject) -> Result<Url, &'static str> {
    let mut url = Url::parse(address).map_err(|_| NO_ADDRESS)?;
    if url.host_str().is_none_or(|host| host.contains('{')) {
        return Err(NO_ADDRESS);
    }
    // The parser writes the braces of a path like this.
    let places = [("%7Bquery%7D", QUERY), ("%7BtestName%7D", TEST_NAME)];
    let mut path = String::new();
    let mut rest = url.path();
    while let Some((at, place, name)) = places
        .iter()
        .filter_map(|(place, name)| Some((rest.find(place)?, place, name)))
        .min()
    {
        let text = format!("\"{}\"", escaped(kind, subject.of(name)));
        path.extend([&rest[..at], &encoded(&text)]);
        rest = &rest[at + place.len()..];
    }
    path.push_str(rest);
    url.set_path(&path);
    if let Some(query) = url.query() {
        let mut parts = Vec::new();
        for part in query.split('&') {
            let has = |text: &str| text.contains(QUERY) || text.contains(TEST_NAME);
            let Some((name, value)) = form_urlencoded::parse(part.as_bytes()).next() else {
                continue;
            };
            // `_a` and `_g` are the state of the Kibana pages, a query inside Rison.
            let pattern = name.to_ascii_lowercase().contains("regex");
            if has(&name) || has(&value) && (pattern || matches!(&*name, "_a" | "_g")) {
                return Err(NO_PHRASE);
            }
            parts.push(if has(&value) {
                let value = fill(kind, &value, subject)?;
                format!("{}={}", encoded(&name), encoded(&value))
            } else {
                part.to_owned()
            });
        }
        url.set_query(Some(&parts.join("&")));
    }
    Ok(url)
}

/// A space as `+` has a meaning only in a query.
fn encoded(text: &str) -> String {
    let encoded: String = form_urlencoded::byte_serialize(text.as_bytes()).collect();
    encoded.replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = r#"x" OR is:unresolved user.email:* or "a\"#;

    #[test]
    fn a_text_is_the_first_line_of_the_message() {
        let of = |name: &str, message: &str| {
            Subject::new(name, message).map(|subject| (subject.test_name, subject.message))
        };
        let pair = |name: &str, message: &str| Some((name.to_owned(), message.to_owned()));
        assert_eq!(
            of(
                "pays",
                "\n \u{1b}[31mError:\u{1b}[39m\tno  cart\0\r\n    at x"
            ),
            pair("pays", "Error: no cart")
        );
        assert_eq!(of("pays", " \n"), pair("pays", "pays"));
        assert_eq!(of("", "no cart"), pair("no cart", "no cart"));
        assert_eq!(of("\u{1b}[0m", "\0"), None);
        let long = Subject::new("x", &"слово ".repeat(100)).unwrap().message;
        assert_eq!(long, "слово ".repeat(33).trim_end());
        let word = Subject::new("x", &"я".repeat(500)).unwrap().message;
        assert_eq!(word.chars().count(), LONGEST);
    }

    #[test]
    fn a_text_never_leaves_its_phrase() {
        let subject = Subject::new("pays", HOSTILE).unwrap();
        for (kind, phrase) in [
            ("sentry", r#""x\" OR is:unresolved user.email:\* or \"a ""#),
            ("kibana", r#""x\" OR is:unresolved user.email:* or \"a\\""#),
            ("grafana", r#""x\" OR is:unresolved user.email:* or \"a\\""#),
        ] {
            let fill = |template: &str| fill(kind, template, &subject);
            assert_eq!(fill("{query}").unwrap(), phrase);
            assert_eq!(fill("\"{query}\"").unwrap(), phrase);
            assert_eq!(
                fill("(level:error or level:fatal) and {testName} and message:{query}").unwrap(),
                format!("(level:error or level:fatal) and \"pays\" and message:{phrase}")
            );
            assert_eq!(
                fill(r#"{app="shop \"a\""} |= "{query}""#).unwrap(),
                format!(r#"{{app="shop \"a\""}} |= {phrase}"#)
            );
            assert_eq!(
                fill("it's fine without a text").unwrap(),
                "it's fine without a text"
            );
            for template in [
                "'{query}'",
                "{app=\"x\"} |= `{query}`",
                "{app=\"x\"} |~ \"{query}\"",
                "up{job=~\"{testName}\"}",
                r#"{"query": {"query_string": {"query": "{query}"}}}"#,
                r#"[{"expr": "{app=\"x\"} |= \"{query}\""}]"#,
                r#"x "a \"{query}\"""#,
                "\"{query}",
                "`\\` |= `{query}`",
            ] {
                assert_eq!(fill(template), Err(NO_PHRASE), "{kind} {template}");
            }
        }
    }

    /// The operator or the function that takes the text decides, not the character
    /// in front of it.
    #[test]
    fn a_text_is_no_regular_expression() {
        let subject = Subject::new("pays", ".*").unwrap();
        for (kind, template) in [
            ("grafana", r#"{app="x"} |~ "error" or "{query}""#),
            ("grafana", r#"{app="x"} |~ "error" or {query}"#),
            (
                "grafana",
                r#"{app="x"} |~ `error` or "timeout" or "{query}""#,
            ),
            ("grafana", r#"{app="x"} !~ "a" or "{query}""#),
            ("grafana", r#"{app="x"} |= "a" |~ "b" or "{query}""#),
            ("grafana", "{app=\"x\"} |~ \"error\"\n  or \"{query}\""),
            ("grafana", r#"{app="x"} | regexp "{query}""#),
            ("grafana", r#"{app="x"} |> "{query}""#),
            ("grafana", r#"{app="x"} !> "<_> a" or "{query}""#),
            ("grafana", r#"{app="x"} | pattern "{query}""#),
            ("grafana", r#"{app="x"} | line_format "{query}""#),
            (
                "grafana",
                r#"{app="x"} | label_format a="b", msg="{query}""#,
            ),
            ("grafana", r#"{app="x"} | json msg="{query}""#),
            ("grafana", r#"label_replace(up, "a", "$1", "b", "{query}")"#),
            ("grafana", r#"label_replace(up, "a", {query}, "b", "(.*)")"#),
            (
                "grafana",
                r#"SELECT * FROM "logs" WHERE "msg" =~ /{query}/"#,
            ),
            ("grafana", r#"SELECT * FROM logs WHERE msg RLIKE "{query}""#),
            (
                "grafana",
                r#"SELECT * FROM logs WHERE msg regexp ("{query}")"#,
            ),
            ("grafana", r#"SELECT match(msg, "{query}") FROM logs"#),
            // What is in a comment does not count for the service.
            ("grafana", "{app=\"x\"} # \"\n |~ \" {query}"),
            ("grafana", "{app=\"x\"} # \"\n |= \"{query}\""),
            ("kibana", r#"FROM logs | WHERE message RLIKE "{query}""#),
            (
                "kibana",
                r#"FROM logs | WHERE message rlike ("a", "{query}")"#,
            ),
            ("kibana", r#"FROM logs | WHERE message LIKE "{query}""#),
            ("kibana", r#"FROM logs | GROK message "{query}""#),
            ("kibana", "message:/a|{query}/"),
            ("kibana", r#"/"/ x" / {query}"#),
            ("kibana", "FROM logs /* \" */ | WHERE a == {query}"),
            ("grafana", r#"{app="x"} |~ ("error" or "{query}")"#),
            ("grafana", r#"{app="x"} |~ "error" OR "{query}""#),
            (
                "grafana",
                r#"SELECT * FROM logs WHERE msg NOT REGEXP BINARY "{query}""#,
            ),
            ("grafana", r#"SELECT * FROM logs WHERE msg ~* "{query}""#),
            (
                "grafana",
                r#"SELECT * FROM logs WHERE msg RLIKE "a" || "{query}""#,
            ),
            ("grafana", "SELECT * FROM /{query}/"),
        ] {
            assert_eq!(fill(kind, template, &subject), Err(NO_PHRASE), "{template}");
        }
        for (kind, template) in [
            ("grafana", r#"{app="x"} |= "error" or "{query}""#),
            ("grafana", r#"{app="x"} |~ "a|b" |= "{query}""#),
            ("grafana", r#"{app=~"x|y", test="{testName}"} != "{query}""#),
            ("grafana", r#"{app="x"} | json | msg="{query}""#),
            (
                "grafana",
                r#"{app="x"} | regexp "(?P<m>a)" | m = "{query}""#,
            ),
            (
                "grafana",
                r#"sum(rate({app="x"} |= "{query}" [5m])) / sum(rate({app="x"} |= "{query}"[5m]))"#,
            ),
            (
                "grafana",
                r#"label_replace(rate({app="x"} |= "{query}" [1m]), "a", "$1", "b", "(.*)")"#,
            ),
            (
                "grafana",
                r#"up{job="{testName}"} or down{job="{testName}"}"#,
            ),
            ("grafana", "message:({query} or {testName})"),
            ("grafana", r#"{app="x"} | logfmt --strict | msg="{query}""#),
            ("grafana", r#"{app="x"} | json != "{query}""#),
            ("grafana", r#"{app="x"} |= "a" or "b" or "{query}" | json"#),
            (
                "grafana",
                r#"SELECT * FROM logs WHERE msg IN ("a", "{query}")"#,
            ),
            ("kibana", "FROM logs | WHERE message == {query}"),
            ("kibana", "match:{query} and issue #12"),
            ("kibana", "url:http://shop.example.test and {query}"),
            (
                "kibana",
                "level:error and (message:{query} or not test:{testName})",
            ),
            ("sentry", "is:unresolved {query}"),
        ] {
            assert!(fill(kind, template, &subject).is_ok(), "{template}");
        }
    }

    #[test]
    fn a_text_is_no_part_of_a_regular_expression_of_kibana() {
        let subject = Subject::new("pays", ".*").unwrap();
        assert!(fill("kibana", "/no {query}/", &subject).is_err());
        assert!(fill("kibana", "/a/ {query} \"/\" {query}", &subject).is_ok());
        assert!(fill("sentry", "url:/cart {query}", &subject).is_ok());
    }

    #[test]
    fn a_text_in_an_address_changes_nothing_else() {
        let subject = Subject::new("..", r"a&b=c#/../\").unwrap();
        let fill = |address: &str| fill_address("kibana", address, &subject);
        let url = |address: &str| fill(address).unwrap().to_string();
        assert_eq!(
            url("https://k.example.test/{testName}/{query}?size=5&a+b=c%20d&q=%22{query}%22"),
            "https://k.example.test/%22..%22/%22a%26b%3Dc%23%2F..%2F%5C%5C%22\
             ?size=5&a+b=c%20d&q=%22a%26b%3Dc%23%2F..%2F%5C%5C%22"
        );
        for address in [
            "https://k.example.test/app?_a=(query:(language:kuery,query:{query}))",
            "https://k.example.test/?{query}=1",
            "https://k.example.test/?query=a&regexp={query}",
            "https://k.example.test/?source={%22query%22:%22{query}%22}",
        ] {
            assert_eq!(fill(address), Err(NO_PHRASE), "{address}");
        }
        for address in ["https://{query}.example.test/", "{query}"] {
            assert_eq!(fill(address), Err(NO_ADDRESS), "{address}");
        }
        // A text can look like the other placeholder.
        let subject = Subject::new("pays", "{testName}").unwrap();
        let url = fill_address("sentry", "https://s.example.test/{query}", &subject).unwrap();
        assert_eq!(url.path(), "/%22%7BtestName%7D%22");
    }
}
