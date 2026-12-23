fn is_stopword(word: &str) -> bool {
    matches!(
        word,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "but"
            | "by"
            | "for"
            | "from"
            | "has"
            | "have"
            | "in"
            | "is"
            | "it"
            | "its"
            | "of"
            | "on"
            | "or"
            | "that"
            | "the"
            | "this"
            | "to"
            | "was"
            | "were"
            | "with"
            | "you"
            | "your"
            | "we"
            | "they"
            | "their"
            | "i"
            | "he"
            | "she"
            | "them"
            | "these"
            | "those"
            | "if"
            | "so"
            | "not"
            | "no"
            | "yes"
            | "do"
            | "does"
            | "did"
            | "can"
            | "will"
    )
}

pub(crate) fn tokenize(piece: &str) -> Vec<String> {
    let mut output = Vec::new();
    for word in
        piece.split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
    {
        // The legacy regular expression skips leading digits, then lowercases
        // each match before splitting underscore-delimited components.
        let word = word.trim_start_matches(|character: char| character.is_ascii_digit());
        let token = word.to_ascii_lowercase();
        if token.len() < 2 || is_stopword(&token) {
            continue;
        }
        let parts = token
            .split('_')
            .filter(|part| part.len() >= 2 && *part != token && !is_stopword(part))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        output.push(token);
        output.extend(parts);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::tokenize;

    #[test]
    fn retains_the_legacy_ascii_words_underscore_parts_and_duplicates() {
        assert_eq!(
            tokenize("🚀3HTTP_Server__DO_rpc 1a 2aB Äthree __ fooBar the from_x 9_88"),
            [
                "http_server__do_rpc",
                "http",
                "server",
                "rpc",
                "ab",
                "three",
                "__",
                "foobar",
                "from_x",
                "_88",
                "88"
            ]
        );
        assert_eq!(
            tokenize("x_the aa_aa aa_aa"),
            ["x_the", "aa_aa", "aa", "aa", "aa_aa", "aa", "aa"]
        );
    }
}
