pub(crate) fn symbol_hint_bonus(content: &str, hints: &[String]) -> u32 {
    (hints
        .iter()
        .filter(|hint| content.contains(hint.as_str()))
        .count()
        * 3) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_case_sensitive_content_substrings_and_duplicate_or_empty_hints() {
        let hints = vec!["renew".into(), "renew".into(), "".into(), "RENEW".into()];
        assert_eq!(symbol_hint_bonus("renewProjectSession()", &hints), 9);
        assert_eq!(symbol_hint_bonus("Файл", &["айл".into()]), 3);
        assert_eq!(symbol_hint_bonus("other", &["RENEW".into()]), 0);
    }
}
