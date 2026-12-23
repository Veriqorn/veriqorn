pub(crate) fn path_hint_boost(file_path: &str, hints: &[String]) -> u32 {
    (hints
        .iter()
        .filter(|hint| file_path.contains(hint.as_str()))
        .count()
        * 2) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_case_sensitive_substrings_and_duplicate_or_empty_hints() {
        let hints = vec!["auth".into(), "auth".into(), "".into(), "Auth".into()];
        assert_eq!(path_hint_boost("src/auth.ts", &hints), 6);
        assert_eq!(path_hint_boost("src/Файл.ts", &["Файл".into()]), 2);
        assert_eq!(path_hint_boost("src/other.ts", &["AUTH".into()]), 0);
    }
}
