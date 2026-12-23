fn normalize_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .to_owned()
}

fn basename(path: &str) -> String {
    let normalized = normalize_path(path);
    normalized.rsplit('/').next().unwrap_or(path).to_owned()
}

pub(crate) fn matches_path(file_path: &str, hint: &str) -> bool {
    let path = normalize_path(file_path);
    let normalized = normalize_path(hint);
    normalized == path
        || normalized.ends_with(&format!("/{path}"))
        || path.ends_with(&format!("/{normalized}"))
}

pub(crate) fn path_hint_bonus(file_path: &str, hints: &[String]) -> u32 {
    let file_basename = basename(file_path);
    (hints
        .iter()
        .filter(|hint| matches_path(file_path, hint) || file_basename == basename(hint))
        .count()
        * 15) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_bun_path_normalization_and_adds_duplicate_hints_independently() {
        let hints = vec![
            "src/auth.ts".into(),
            "auth.ts".into(),
            "auth.ts".into(),
            "./src/auth.ts".into(),
            "".into(),
        ];
        assert_eq!(path_hint_bonus("src\\auth.ts", &hints), 60);
        assert_eq!(path_hint_bonus("docs/auth.ts", &hints), 60);
        assert_eq!(path_hint_bonus("src/profile.ts", &hints), 0);
        assert_eq!(path_hint_bonus("src/Файл.ts", &["Файл.ts".into()]), 15);
        assert_eq!(normalize_path("././src\\auth.ts"), "./src/auth.ts");
    }
}
