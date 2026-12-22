//! The command of a rerun: the selected tests in the template of an execution
//! profile.
//!
//! CI and agents give the command to a shell, and a test name is untrusted text.
//! A name of plain characters goes in as it is: it is one word that means itself
//! however often a shell reads it. Any other name is quoted, which is safe only
//! when exactly one shell reads it, and as an argument that a test runner takes
//! for a test. The server does not guess what a template does. It knows the form
//! of the ordinary ones, and there is no command for any other.

use serde_json::Value;
use std::mem;

const DEFAULT_COMMAND: &str = r#"npx playwright test --grep "{{selectorExpression}}""#;

/// The place of all tests in one expression.
const EXPRESSION: &str = "{{selectorExpression}}";
/// The place of the whole arguments that select the tests.
const ARGUMENTS: &str = "{{selectorArgs}}";

/// Escapes a test name for the regular expression of `--grep`.
///
/// npm 7 and 8 put the arguments of `npx` and of a script into double quotes and
/// let another shell read them, and an old `bun run` in a script even leaves out
/// the quotes. So what starts or ends a command there is written as a code, and a
/// name never looks like an option.
fn escape_pattern(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    // Playwright reads `/…/` with flags as a regular expression of its own.
    let expression = value
        .strip_prefix('/')
        .and_then(|rest| rest.rsplit_once('/'))
        .is_some_and(|(_, flags)| flags.chars().all(|c| c.is_ascii_alphabetic()));
    for (index, character) in value.chars().enumerate() {
        match character {
            '/' if index == 0 && expression => {
                escaped.push_str("[/]");
                continue;
            }
            '"' | '\'' | '`' | '$' | ';' | '&' | '|' | '<' | '>' | '\0'..='\x1f' => {
                escaped.push_str(&format!("\\x{:02x}", u32::from(character)));
                continue;
            }
            '-' if index == 0 => {
                escaped.push_str("[-]");
                continue;
            }
            '.' | '*' | '+' | '?' | '^' | '{' | '}' | '(' | ')' | '[' | ']' | '\\' => {
                escaped.push('\\');
            }
            _ => {}
        }
        escaped.push(character);
    }
    escaped
}

/// The start of an expression for more than one test.
const ALTERNATIVES: &str = "(?:";

/// The expression that selects the tests, and the arguments for the runner.
/// `selectors` are the stored ones: objects with `kind` and `value`.
pub fn selection(framework: &str, selectors: &[Value]) -> (String, Vec<String>) {
    let values = selectors.iter().map(|selector| {
        let value = selector["value"].as_str().unwrap_or_default().trim();
        match (framework, selector["kind"].as_str()) {
            ("playwright", _) => escape_pattern(value),
            (_, Some("testName")) => value.split_whitespace().collect(),
            _ => value.to_owned(),
        }
    });
    if framework == "playwright" {
        let mut expression = values.collect::<Vec<_>>().join("|");
        if selectors.len() > 1 {
            // For a shell that reads it without quotes this is an error, not a
            // command after a `|`.
            expression = format!("{ALTERNATIVES}{expression})");
        }
        let arguments = vec!["--grep".to_owned(), expression.clone()];
        (expression, arguments)
    } else {
        let expression = values.collect::<Vec<_>>().join(",");
        let arguments = vec![format!("-Dtest={expression}")];
        (expression, arguments)
    }
}

/// Fills the placeholders in one pass: a test name that looks like a placeholder
/// stays as it is. `None` when a name cannot be put safely where a placeholder
/// is. `arguments` hold the expression and nothing else from a client.
pub fn render(template: &str, expression: &str, arguments: &[String]) -> Option<String> {
    let template = if template.trim().is_empty() {
        DEFAULT_COMMAND
    } else {
        template.trim()
    };
    let plain = is_plain(expression) && !expression.starts_with('-');
    let expression = [expression.to_owned()];
    let mut command = String::new();
    let mut done = 0;
    while let Some((at, name)) = [EXPRESSION, ARGUMENTS]
        .into_iter()
        .filter_map(|name| Some((done + template[done..].find(name)?, name)))
        .min()
    {
        let values = if name == ARGUMENTS {
            arguments
        } else {
            &expression
        };
        command.push_str(&template[done..at]);
        if plain {
            command.push_str(&values.join(" "));
        } else {
            command.push_str(&quoted(values, argument(template, at, name, values)?));
        }
        done = at + name.len();
    }
    command.push_str(&template[done..]);
    Some(command.trim().to_owned())
}

/// Whether the text is one word that means itself in every shell command.
fn is_plain(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('#')
        && word
            .chars()
            .all(|character| character.is_alphanumeric() || "_@%+=:,./-#".contains(character))
}

/// The quotes around a placeholder.
#[derive(Clone, Copy, PartialEq)]
enum Quotes {
    None,
    Single,
    Double,
}

fn quoted(values: &[String], quotes: Quotes) -> String {
    match quotes {
        Quotes::None => {
            let words = values.iter().map(|value| {
                if is_plain(value) {
                    value.clone()
                } else {
                    format!("'{}'", escape_single(value))
                }
            });
            words.collect::<Vec<_>>().join(" ")
        }
        Quotes::Single => escape_single(&values.join(" ")),
        Quotes::Double => escape_double(&values.join(" ")),
    }
}

/// For the inside of single quotes: they end, a quote follows, they begin again.
fn escape_single(value: &str) -> String {
    value.replace('\'', r"'\''")
}

/// For the inside of double quotes. A backslash stays single where the shell
/// keeps it, so that an ordinary expression reads as it is.
fn escape_double(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        let special = match character {
            '"' | '`' | '$' => true,
            '\\' => matches!(characters.peek(), None | Some('\\' | '"' | '`' | '$')),
            _ => false,
        };
        if special {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// A word of the template, as a shell reads it.
#[derive(Default)]
struct Word {
    /// Without the quotes and the placeholders. A variable stays as it is
    /// written.
    text: String,
    /// The placeholders: the position in the template, the quotes around it, and
    /// the length of `text` in front of it.
    places: Vec<(usize, Quotes, usize)>,
}

/// Splits a template into commands, and those into words. `None` when it has
/// more than words, quotes, variables and commands one after another, because
/// then a name may be read in another way or by another program.
fn commands(template: &str) -> Option<Vec<Vec<Word>>> {
    let mut commands = Vec::new();
    let mut command: Vec<Word> = Vec::new();
    let mut word: Option<Word> = None;
    let mut quotes = Quotes::None;
    let mut at = 0;
    while let Some(character) = template[at..].chars().next() {
        let rest = &template[at..];
        let mut places = [EXPRESSION, ARGUMENTS].into_iter();
        if let Some(name) = places.find(|name| rest.starts_with(name)) {
            let word = word.get_or_insert_default();
            word.places.push((at, quotes, word.text.len()));
            at += name.len();
            continue;
        }
        let mut length = character.len_utf8();
        match (quotes, character) {
            (Quotes::Single, '\'') | (Quotes::Double, '"') => quotes = Quotes::None,
            (Quotes::None, '\'' | '"') => {
                word.get_or_insert_default();
                quotes = if character == '"' {
                    Quotes::Double
                } else {
                    Quotes::Single
                };
            }
            (Quotes::None, ' ' | '\t') => command.extend(word.take()),
            (Quotes::None, ';' | '\n' | '&' | '|') => {
                if matches!(character, '&' | '|') {
                    // One of them alone means something else.
                    length = 2;
                    if !rest[1..].starts_with(character) {
                        return None;
                    }
                }
                command.extend(word.take());
                commands.push(mem::take(&mut command));
            }
            (Quotes::None, '#') if word.is_none() => return None,
            (Quotes::Double, '\\' | '`') => return None,
            (Quotes::None, _) if character != '$' && !is_literal(character) => return None,
            _ => {
                if character == '$' && quotes != Quotes::Single {
                    length = variable(rest)?;
                }
                let word = word.get_or_insert_default();
                word.text.push_str(&rest[..length]);
            }
        }
        at += length;
    }
    command.extend(word);
    commands.push(command);
    (quotes == Quotes::None).then_some(commands)
}

/// Characters that end no word and need no quotes.
fn is_literal(character: char) -> bool {
    character.is_alphanumeric() || "_@%+=:,./-#~".contains(character)
}

/// The length of the variable at the start of `text`: `$NAME` or `${NAME}`. A `$`
/// at the end of a pattern in double quotes is itself.
fn variable(text: &str) -> Option<usize> {
    let after = &text[1..];
    let (name, braces) = match after.strip_prefix('{') {
        Some(name) => (name, true),
        None => (after, false),
    };
    let end = name.find(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    let length = end.unwrap_or(name.len());
    if length == 0 {
        return (after.starts_with('"') || after.starts_with(')')).then_some(1);
    }
    let named = !name.starts_with(|c: char| c.is_ascii_digit());
    let closed = !braces || name[length..].starts_with('}');
    let around = if braces { 3 } else { 1 };
    (named && closed).then_some(around + length)
}

/// The quotes around the placeholder at `at`, when `values` are safe there in
/// quotes: one shell reads them, as the choice of tests of a known test runner.
fn argument(template: &str, at: usize, name: &str, values: &[String]) -> Option<Quotes> {
    let commands = commands(template)?;
    let here = |word: &Word| word.places.iter().any(|(place, ..)| *place == at);
    let (command, position) = commands
        .iter()
        .find_map(|command| Some((command, command.iter().position(here)?)))?;
    let word = &command[position];
    let &[(_, quotes, length)] = word.places.as_slice() else {
        return None;
    };
    let before: Vec<&str> = command[..position]
        .iter()
        .map(|word| word.text.as_str())
        .collect();
    let runner = Runner::of(&before)?;
    if runner.expands && values.iter().any(|value| value.contains(['$', '`']))
        || runner.script && values.iter().any(|value| separates_commands(value))
    {
        return None;
    }
    let allowed = if name == ARGUMENTS {
        word.text.is_empty() && (quotes == Quotes::None || values.len() == 1)
    } else {
        let prefix = &word.text[..length];
        let option = prefix.is_empty() && values.iter().any(|value| value.starts_with('-'));
        // The name would become a part of the name of a variable.
        let variable = prefix.contains('$');
        !option && !variable && runner.takes_test(before.last().copied(), prefix)
    };
    allowed.then_some(quotes)
}

/// Whether a shell that reads the text without quotes would find another command or
/// a file in it. [`escape_pattern`] leaves nothing of that.
fn separates_commands(value: &str) -> bool {
    value.contains([';', '&', '<', '>', '\n', '\r'])
        || value.contains('|') && !value.starts_with(ALTERNATIVES)
}

/// How a test runner takes the tests to run.
struct Runner {
    options: &'static [&'static str],
    /// An option and its value may be two words.
    apart: bool,
    /// A word without an option names tests too.
    alone: bool,
    /// npm 7 and 8 let another shell read the arguments in double quotes. Only
    /// [`escape_pattern`] leaves nothing there that it would expand.
    expands: bool,
    /// A script can start `bun run`, and up to version 1.1.31 that writes the
    /// arguments into a new command line without quotes.
    script: bool,
}

const MAVEN: Runner = Runner {
    options: &["-Dtest", "-Dit.test"],
    apart: false,
    alone: false,
    expands: false,
    script: false,
};
const GRADLE: Runner = Runner {
    options: &["--tests"],
    apart: true,
    alone: false,
    expands: false,
    script: false,
};
const PYTEST: Runner = Runner {
    options: &["-k"],
    apart: true,
    alone: true,
    expands: false,
    script: false,
};
const PLAYWRIGHT: Runner = Runner {
    options: &["--grep", "-g"],
    apart: true,
    alone: true,
    expands: false,
    script: false,
};
/// A script of `package.json`. The package manager passes the arguments on.
const SCRIPT: Runner = Runner {
    options: &["--grep", "-g", "-t", "--testNamePattern"],
    apart: true,
    alone: false,
    expands: false,
    script: true,
};

/// Options of test runners that take no value.
const FLAGS: &[&str] = &["--", "-v", "-vv", "-q", "-x", "-s", "--headed"];

impl Runner {
    /// The runner that a command starts. `words` are those in front of the
    /// placeholder.
    fn of(words: &[&str]) -> Option<Self> {
        let assignments = words.iter().take_while(|word| is_assignment(word));
        let (program, words) = words[assignments.count()..].split_first()?;
        let program = program.rsplit('/').next()?;
        match (program, words) {
            ("mvn" | "mvnw", _) => Some(MAVEN),
            ("gradle" | "gradlew", _) => Some(GRADLE),
            ("pytest", _)
            | ("python" | "python3", ["-m", "pytest", ..])
            | ("poetry" | "pipenv" | "uv", ["run", "pytest", ..]) => Some(PYTEST),
            ("playwright", ["test", ..]) => Some(PLAYWRIGHT),
            // `bun run` and `bun <script>` are not here. Up to version 1.1.31 they
            // write the arguments into a new command line without quotes, and a
            // script can have the name of any program. `bun test` is no script.
            ("bun", ["x" | "test", ..]) | ("npx" | "bunx" | "npm" | "pnpm" | "yarn", _) => {
                let runner = Self::of_package_manager(program, words)?;
                Some(Self {
                    expands: true,
                    ..runner
                })
            }
            _ => None,
        }
    }

    fn of_package_manager(manager: &str, mut words: &[&str]) -> Option<Self> {
        while let [option, rest @ ..] = words {
            words = match (*option, rest) {
                ("-y" | "--yes" | "--no" | "--no-install" | "--bun" | "-s" | "--silent", _) => rest,
                (
                    "--prefix" | "--cwd" | "--dir" | "-C" | "--filter" | "--workspace",
                    [_, rest @ ..],
                ) => rest,
                _ => break,
            };
        }
        let direct = matches!(manager, "npx" | "bunx");
        let started = match words {
            _ if direct => words,
            ["exec", "--", started @ ..] | ["exec" | "dlx" | "x", started @ ..] => started,
            ["run", started @ ..] if started.starts_with(&["playwright", "test"]) => started,
            ["test", ..] | ["run" | "run-script", _, ..] => return Some(SCRIPT),
            // No command of a package manager has such a name.
            [script, ..] if script.starts_with("test:") => return Some(SCRIPT),
            _ => words,
        };
        match started {
            [tool, "test", ..] if *tool == "playwright" || tool.starts_with("playwright@") => {
                Some(PLAYWRIGHT)
            }
            _ => None,
        }
    }

    /// Whether a word that starts with `prefix` and follows `last` names tests.
    fn takes_test(&self, last: Option<&str>, prefix: &str) -> bool {
        let last = last.unwrap_or_default();
        let glued = self.options.iter().any(|option| {
            let value = prefix.strip_prefix(option);
            value.is_some_and(|value| value.starts_with('='))
        });
        // The word may be the value of an option that means something else.
        let taken = last.starts_with('-') && !last.contains('=') && !FLAGS.contains(&last);
        glued
            || self.apart && self.options.contains(&last)
            || self.alone && prefix.is_empty() && !taken
    }
}

/// Whether a word in front of the program sets a variable for it.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Names that try to leave each kind of place. `canary` must never appear.
    #[cfg(unix)]
    const HOSTILE: &[&str] = &[
        "a'; touch canary; '",
        "a\"; touch canary; \"",
        "a; touch canary",
        "a | touch canary",
        "a & touch canary",
        "a > canary",
        "$(touch canary)",
        "`touch canary`",
        "${IFS}$HOME",
        r"a\",
        r"a\' \\$x \`y` \",
        r#"\"; touch canary #"#,
        "* ? [ab] {a,b} ~ !x %PATH% ^",
        "#comment",
        "~",
        "-Dexec.executable=touch -Dexec.args=canary",
        "тест «1» ",
    ];

    fn selectors(names: &[&str]) -> Vec<Value> {
        names
            .iter()
            .map(|name| json!({"kind": "frameworkId", "value": name}))
            .collect()
    }

    /// A directory where `npx`, `mvn` and the like print their arguments.
    #[cfg(unix)]
    struct Shells(std::path::PathBuf);

    #[cfg(unix)]
    impl Shells {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            for directory in ["bin", "work"] {
                std::fs::create_dir_all(path.join(directory)).unwrap();
            }
            for name in ["npx", "npm", "pnpm", "yarn", "mvn", "gradle", "pytest"] {
                let program = path.join("bin").join(name);
                std::fs::write(&program, "#!/bin/sh\nprintf '<%s>' \"$@\"\n").unwrap();
                let mode = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(program, mode).unwrap();
            }
            Self(path)
        }

        /// What the command prints. It must not write a file.
        fn run(&self, command: &str) -> String {
            let path = std::env::var("PATH").unwrap();
            let path = format!("{}:{path}", self.0.join("bin").display());
            let work = self.0.join("work");
            let outputs = ["sh", "bash"].map(|shell| {
                let output = std::process::Command::new(shell)
                    .args(["-c", command])
                    .env("PATH", &path)
                    .current_dir(&work)
                    .output()
                    .unwrap();
                let files = std::fs::read_dir(&work).unwrap().count();
                assert_eq!(files, 0, "{shell}: {command}");
                String::from_utf8(output.stdout).unwrap()
            });
            assert_eq!(outputs[0], outputs[1], "{command}");
            outputs[0].clone()
        }
    }

    #[cfg(unix)]
    impl Drop for Shells {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Lets real shells read the commands: each name arrives as it is, and
    /// nothing else runs.
    #[cfg(unix)]
    #[test]
    fn a_shell_reads_every_name_as_text() {
        let shells = Shells::new();
        let mut cases: Vec<Vec<&str>> = HOSTILE.iter().map(|name| vec![*name]).collect();
        cases.push(vec!["a", "touch canary"]);
        cases.push(HOSTILE.to_vec());
        for names in cases {
            for (framework, templates) in [
                (
                    "playwright",
                    [
                        (
                            "npx playwright test --grep \"{{selectorExpression}}\"",
                            "<playwright><test><--grep><E>",
                        ),
                        (
                            "npx playwright test --grep '{{selectorExpression}}' --headed",
                            "<playwright><test><--grep><E><--headed>",
                        ),
                        (
                            "CI=1 npx --yes playwright test {{selectorArgs}}",
                            "<--yes><playwright><test><--grep><E>",
                        ),
                        (
                            "npm run e2e -- --grep={{selectorExpression}} || true",
                            "<run><e2e><--><--grep=E>",
                        ),
                        (
                            "cd . && pytest -k \"{{selectorExpression}}\"\nexit 0",
                            "<-k><E>",
                        ),
                    ],
                ),
                (
                    "junit",
                    [
                        (
                            "mvn test -Dtest=\"{{selectorExpression}}\"",
                            "<test><-Dtest=E>",
                        ),
                        (
                            "mvn -B test \"-Dtest={{selectorExpression}}\" -DfailIfNoTests=false",
                            "<-B><test><-Dtest=E><-DfailIfNoTests=false>",
                        ),
                        ("mvn test {{selectorArgs}}", "<test><-Dtest=E>"),
                        ("mvn test '{{selectorArgs}}'", "<test><-Dtest=E>"),
                        (
                            "gradle test --tests '*{{selectorExpression}}*'",
                            "<test><--tests><*E*>",
                        ),
                    ],
                ),
            ] {
                let (expression, arguments) = selection(framework, &selectors(&names));
                for (template, expected) in templates {
                    let command = render(template, &expression, &arguments).unwrap();
                    let expected = expected.replace('E', &expression);
                    assert_eq!(shells.run(&command), expected, "{command}");
                }
            }
        }
    }

    /// npm 7 and 8 give the arguments to another shell in double quotes.
    #[cfg(unix)]
    #[test]
    fn a_pattern_survives_the_second_shell_of_npm() {
        let shells = Shells::new();
        for name in HOSTILE {
            let (expression, _) = selection("playwright", &selectors(&[name]));
            let argument = serde_json::to_string(&expression).unwrap();
            let command = format!("npx {argument}");
            assert_eq!(shells.run(&command), format!("<{expression}>"));
        }
    }

    /// A script can start `bun run`, and Bun up to version 1.1.31 writes the
    /// arguments of a script into a new command line without quotes.
    #[cfg(unix)]
    #[test]
    fn a_name_is_no_command_for_a_script_that_uses_an_old_bun() {
        let shells = Shells::new();
        let bun = "#!/bin/sh\nshift 3\nexec sh -c \"playwright test $*\"\n";
        std::fs::write(shells.0.join("bin/npm"), bun).unwrap();
        let mut cases: Vec<Vec<&str>> = HOSTILE.iter().map(|name| vec![*name]).collect();
        cases.push(vec!["a", "touch canary"]);
        cases.push(vec!["a\ntouch canary"]);
        cases.push(HOSTILE.to_vec());
        for names in cases {
            let (expression, arguments) = selection("playwright", &selectors(&names));
            for template in [
                "npm run e2e -- --grep \"{{selectorExpression}}\"",
                "npm run e2e -- {{selectorArgs}}",
            ] {
                shells.run(&render(template, &expression, &arguments).unwrap());
            }
        }
        // A name for JUnit has no codes for these characters.
        let separate = |name: &&&str| name.contains([';', '&', '|', '>']);
        for name in HOSTILE.iter().filter(separate).chain(&["a\ntouch canary"]) {
            let (expression, arguments) = selection("junit", &selectors(&[name]));
            for template in [
                "npm test -- -t \"{{selectorExpression}}\"",
                "yarn test:unit {{selectorArgs}}",
            ] {
                assert_eq!(render(template, &expression, &arguments), None, "{name}");
            }
            assert!(render("mvn test {{selectorArgs}}", &expression, &arguments).is_some());
        }
    }

    /// Each of these gives the text to another shell or runs another program.
    #[test]
    fn an_unusual_template_takes_plain_names_only() {
        for template in [
            "bash -c 'npx playwright test --grep \"{{selectorExpression}}\"'",
            "bash -c \"npx playwright test --grep '{{selectorExpression}}'\"",
            "bash -euxc \"npx playwright test --grep '{{selectorExpression}}'\"",
            "bash -c -- \"npx playwright test --grep '{{selectorExpression}}'\"",
            "sh -c -e \"mvn test -Dtest='{{selectorExpression}}'\"",
            "bash -o pipefail -c \"mvn test -Dtest={{selectorExpression}}\"",
            "sh -c \"mvn test {{selectorArgs}}\"",
            "sh -c 'mvn test \"$@\"' mvn \"{{selectorArgs}}\"",
            "echo \"mvn test -Dtest={{selectorExpression}}\" | bash",
            "echo mvn test {{selectorArgs}} | sh",
            "mvn test {{selectorArgs}} | sh",
            "mvn test {{selectorArgs}} > run.sh; sh run.sh",
            "bash <<< \"mvn test {{selectorArgs}}\"",
            "bash <<END\nmvn test {{selectorArgs}}\nEND",
            "bash -s <<END\nmvn test -Dtest=\"{{selectorExpression}}\"\nEND",
            "env bash -c \"mvn {{selectorArgs}}\"",
            "find . -exec sh -c \"mvn {{selectorArgs}}\" ';'",
            "T=\"{{selectorExpression}}\"; eval \"mvn test -Dtest=$T\"",
            "T=\"{{selectorExpression}}\" mvn test",
            "echo \"{{selectorExpression}}\" | xargs mvn test",
            "ssh ci mvn test {{selectorArgs}}",
            "eval mvn test {{selectorArgs}}",
            "docker run image mvn test {{selectorArgs}}",
            "npx cross-env-shell playwright test --grep \"{{selectorExpression}}\"",
            "npx -c \"playwright test --grep '{{selectorExpression}}'\"",
            "npx concurrently \"playwright test --grep {{selectorExpression}}\"",
            "pnpm exec -c playwright test --grep \"{{selectorExpression}}\"",
            "npx playwright test --config \"{{selectorExpression}}\"",
            "mvn test \"{{selectorExpression}}\"",
            "mvn test -Dtest \"{{selectorExpression}}\"",
            "mvn test -Dtest=`echo {{selectorExpression}}`",
            "mvn test -Dtest=$(echo {{selectorExpression}})",
            "mvn test -Dtest=$'{{selectorExpression}}'",
            "mvn test -Dtest=\"${NAME:-{{selectorExpression}}}\"",
            "mvn test -Dtest=\"$NAME{{selectorExpression}}\"",
            "mvn test -Dtest=\\{{selectorExpression}}",
            "mvn test -Dtest=${{selectorExpression}}",
            "mvn test -Dtest=\"{{selectorExpression}}",
            "mvn test & mvn test -Dtest={{selectorExpression}}",
            "bun run test:e2e -- --grep \"{{selectorExpression}}\"",
            "bun run e2e --grep \"{{selectorExpression}}\"",
            "bun test:e2e --grep \"{{selectorExpression}}\"",
            "bun --bun run e2e --grep \"{{selectorExpression}}\"",
            "bun --filter web test --grep \"{{selectorExpression}}\"",
            "bun run playwright test --grep \"{{selectorExpression}}\"",
            "bun playwright test --grep \"{{selectorExpression}}\"",
            "bun exec playwright test --grep \"{{selectorExpression}}\"",
        ] {
            let render = |expression: &str| {
                let arguments = [format!("-Dtest={expression}")];
                render(template, expression, &arguments)
            };
            for name in [
                "a b",
                "a;b",
                "a'b",
                "$HOME",
                "a|b",
                "Foo -Dexec.executable=x",
                "-Dexec.executable=x",
                "#a",
                "",
            ] {
                assert_eq!(render(name), None, "{template}: {name}");
            }
            assert!(render("Login.opens#1").is_some(), "{template}");
        }
    }

    /// Only a pattern for Playwright has codes for what a shell expands.
    #[test]
    fn the_second_shell_of_npm_gets_nothing_to_expand() {
        for name in ["opens $(touch canary)", "opens `touch canary`", "a $HOME"] {
            let selectors = [json!({"kind": "frameworkId", "value": name})];
            let render = |framework: &str, template: &str| {
                let (expression, arguments) = selection(framework, &selectors);
                render(template, &expression, &arguments)
            };
            for template in [
                "npm run e2e -- -t \"{{selectorExpression}}\"",
                "npx playwright test --grep '{{selectorExpression}}'",
            ] {
                assert_eq!(render("junit", template), None, "{template} {name}");
                assert!(
                    render("playwright", template).is_some(),
                    "{template} {name}"
                );
            }
            assert!(render("junit", "mvn test {{selectorArgs}}").is_some());
        }
    }

    #[test]
    fn a_name_between_slashes_is_no_expression_of_its_own() {
        // As Playwright reads the argument of `--grep`.
        let is_expression = |pattern: &str| {
            pattern
                .strip_prefix('/')
                .and_then(|rest| rest.rsplit_once('/'))
                .is_some_and(|(_, flags)| flags.chars().all(|c| "dgimsuvy".contains(c)))
        };
        for (name, expected) in [
            ("/login/", "[/]login/"),
            ("/login/i", "[/]login/i"),
            ("/a (b)/", r"[/]a \(b\)/"),
            ("//", "[/]/"),
            ("/", "/"),
            ("/api/users returns 200", "/api/users returns 200"),
        ] {
            let (expression, arguments) = selection("playwright", &selectors(&[name]));
            assert_eq!(expression, expected, "{name}");
            assert!(!is_expression(&expression), "{name}");
            let command = render("", &expression, &arguments).unwrap();
            assert!(command.contains(expected), "{command}");
        }
        let (expression, _) = selection("playwright", &selectors(&["/a/", "/b/"]));
        assert!(!is_expression(&expression), "{expression}");
    }

    #[test]
    fn a_name_is_no_option() {
        let quoted = |template: &str| render(template, "-x y", &["-Dtest=-x y".to_owned()]);
        assert_eq!(
            quoted("gradle test --tests \"{{selectorExpression}}\""),
            None
        );
        assert_eq!(quoted("pytest \"{{selectorExpression}}\""), None);
        assert_eq!(
            quoted("mvn test {{selectorArgs}}").unwrap(),
            "mvn test '-Dtest=-x y'"
        );
        let selectors = [json!({"kind": "testName", "value": "-g x"})];
        let (expression, arguments) = selection("playwright", &selectors);
        assert_eq!(arguments, ["--grep", "[-]g x"]);
        assert_eq!(
            render("", &expression, &arguments).unwrap(),
            "npx playwright test --grep \"[-]g x\""
        );
    }

    #[test]
    fn ordinary_templates_take_names_with_spaces() {
        for template in [
            "npx playwright test --grep \"{{selectorExpression}}\"",
            "npx -y playwright@1.50 test -g '{{selectorExpression}}'",
            "./node_modules/.bin/playwright test --grep=\"{{selectorExpression}}\"",
            "cd e2e && CI=true npx playwright test --project=$BROWSER --grep \"^{{selectorExpression}}$\"",
            "npm ci; npm --prefix e2e run test:e2e -- --grep \"{{selectorExpression}}\"",
            "npm test -- -t \"{{selectorExpression}}\" || exit 1",
            "yarn playwright test {{selectorArgs}}",
            "yarn run playwright test {{selectorArgs}}",
            "pnpm --filter web exec playwright test {{selectorArgs}}",
            "pnpm test:e2e --grep \"{{selectorExpression}}\"",
            "npm exec -- playwright test \"{{selectorExpression}}\"",
            "bunx playwright test --headed \"{{selectorExpression}}\"",
            "bun x playwright test --grep \"{{selectorExpression}}\"",
            "bun test -t \"{{selectorExpression}}\"",
            "pytest \"{{selectorExpression}}\" -v",
            "pytest tests -k \"{{selectorExpression}}\"",
            "python -m pytest -k '{{selectorExpression}}'",
            "uv run pytest -k \"{{selectorExpression}}\"",
            "mvn test -Dtest=\"{{selectorExpression}}\"",
            "./mvnw -B -pl core test -Dit.test={{selectorExpression}}",
            "mvn test {{selectorArgs}} -DfailIfNoTests=false",
            "./gradlew :app:test --tests \"{{selectorExpression}}\"",
        ] {
            let command = render(template, "logs in", &["-Dtest=logs in".to_owned()]);
            let command = command.unwrap_or_else(|| panic!("{template}"));
            assert!(command.contains("logs in"), "{command}");
        }
    }

    #[test]
    fn ordinary_templates_and_names_read_as_before() {
        let (expression, arguments) = selection("playwright", &selectors(&["logs in (a.b)"]));
        assert_eq!(expression, r"logs in \(a\.b\)");
        assert_eq!(arguments, ["--grep", r"logs in \(a\.b\)"]);
        for template in ["", "npx playwright test --grep \"{{selectorExpression}}\""] {
            assert_eq!(
                render(template, &expression, &arguments).unwrap(),
                r#"npx playwright test --grep "logs in \(a\.b\)""#
            );
        }
        let (expression, arguments) = selection("junit", &selectors(&["LoginTest#opens"]));
        for (template, command) in [
            (
                "mvn test -Dtest={{selectorExpression}}",
                "mvn test -Dtest=LoginTest#opens",
            ),
            (
                "mvn test {{selectorArgs}}",
                "mvn test -Dtest=LoginTest#opens",
            ),
        ] {
            assert_eq!(render(template, &expression, &arguments).unwrap(), command);
        }
    }

    #[test]
    fn java_names_lose_their_spaces_and_a_placeholder_in_a_name_is_not_filled() {
        let selectors = [
            json!({"kind": "testName", "value": "Login Test#opens `it`"}),
            json!({"kind": "frameworkId", "value": "A b"}),
        ];
        let (expression, arguments) = selection("junit", &selectors);
        assert_eq!(expression, "LoginTest#opens`it`,A b");
        assert_eq!(
            render("mvn test {{selectorArgs}}", &expression, &arguments).unwrap(),
            "mvn test '-Dtest=LoginTest#opens`it`,A b'"
        );
        let (expression, arguments) = selection("playwright", &selectors[..1]);
        assert_eq!(expression, r"Login Test#opens \x60it\x60");
        assert_eq!(
            render("", &expression, &arguments).unwrap(),
            r#"npx playwright test --grep "Login Test#opens \x60it\x60""#
        );
        assert_eq!(
            render(
                "pytest {{selectorExpression}} {{selectorArgs}}",
                "{{selectorArgs}}",
                &[]
            )
            .unwrap(),
            "pytest '{{selectorArgs}}'"
        );
    }
}
