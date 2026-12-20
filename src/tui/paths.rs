//! Paths that a person types, or drops on the terminal.

use std::path::{Path, PathBuf};

/// Longest paste that can be a list of files.
const MAX_PASTE_BYTES: usize = 16 * 1024;

/// A path as a person types it, with `~` for the home directory.
pub(super) fn full(text: &str) -> PathBuf {
    let path = match (text.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(text),
    };
    std::path::absolute(&path).unwrap_or(path)
}

/// Add the letters that all matching files have in common.
pub(super) fn complete(text: &str) -> String {
    let (directory, start) = match text.rfind('/') {
        Some(at) => text.split_at(at + 1),
        None => ("", text),
    };
    let Ok(entries) = std::fs::read_dir(full(directory)) else {
        return text.into();
    };
    let names = entries.filter_map(|entry| {
        let entry = entry.ok()?;
        let mut name = entry.file_name().into_string().ok()?;
        let is_hidden = name.starts_with('.') && !start.starts_with('.');
        if is_hidden || !name.starts_with(start) {
            return None;
        }
        if entry.path().is_dir() {
            name.push('/');
        }
        Some(name)
    });
    let common = names.reduce(|a, b| {
        let same = a.chars().zip(b.chars()).take_while(|(a, b)| a == b);
        same.map(|(c, _)| c).collect()
    });
    match common {
        Some(common) => format!("{directory}{common}"),
        None => text.into(),
    }
}

/// The files of a paste that has nothing else. A terminal pastes the paths
/// of files that the person drops on it, written as for a shell.
pub(super) fn pasted_files(text: &str) -> Vec<PathBuf> {
    let text = text.trim();
    if text.len() > MAX_PASTE_BYTES || !text.starts_with(['/', '\'', '"']) {
        return Vec::new();
    }
    let is_file = |path: &Path| path.is_absolute() && path.is_file();
    if is_file(Path::new(text)) {
        return vec![text.into()];
    }
    let files: Vec<PathBuf> = shell_words(text).into_iter().map(PathBuf::from).collect();
    match files.iter().all(|file| is_file(file)) {
        true => files,
        false => Vec::new(),
    }
}

/// Split as a shell does, with quotes and backslashes.
fn shell_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if open == c => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None | Some('"'), '\\') => word.extend(chars.next()),
            (None, c) if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            (_, c) => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shell_words_reads_quotes_and_backslashes() {
        for (text, expected) in [
            ("", vec![]),
            ("/a", vec!["/a"]),
            ("/a /b\n/c ", vec!["/a", "/b", "/c"]),
            (r"/a\ b /c", vec!["/a b", "/c"]),
            (r"'/a b' '/it'\''s'", vec!["/a b", "/it's"]),
            (r#""/a \"b\"""#, vec![r#"/a "b""#]),
            ("'/open ", vec!["/open "]),
            (r"/end\", vec!["/end"]),
        ] {
            assert_eq!(shell_words(text), expected, "{text}");
        }
    }

    #[test]
    fn test_pasted_files_must_all_exist() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| {
            let path = directory.path().join(name);
            std::fs::write(&path, "x").unwrap();
            path
        };
        let (plain, spaced) = (path("a.txt"), path("b ü.txt"));
        let (a, b) = (plain.display(), spaced.display());
        assert_eq!(pasted_files(&format!("{a}\n")), [plain.as_path()]);
        assert_eq!(pasted_files(&b.to_string()), [spaced.as_path()]);
        assert_eq!(
            pasted_files(&format!("'{b}' {a}")),
            [spaced.as_path(), plain.as_path()]
        );
        for text in [
            format!("{a} and more"),
            format!("see {a}"),
            format!("{a} /nowhere/at/all"),
            directory.path().display().to_string(),
            "a.txt".into(),
            "/".repeat(MAX_PASTE_BYTES + 1),
            String::new(),
        ] {
            assert!(pasted_files(&text).is_empty(), "{text:.80}");
        }
    }

    #[test]
    fn test_complete_adds_what_all_names_share() {
        let directory = tempfile::tempdir().unwrap();
        for name in ["report-1.txt", "report-2.txt", ".hidden"] {
            std::fs::write(directory.path().join(name), "x").unwrap();
        }
        std::fs::create_dir(directory.path().join("sub")).unwrap();
        let root = directory.path().display();
        for (text, expected) in [
            ("re", "report-"),
            ("report-1", "report-1.txt"),
            ("s", "sub/"),
            (".h", ".hidden"),
            ("none", "none"),
        ] {
            let completed = complete(&format!("{root}/{text}"));
            assert_eq!(completed, format!("{root}/{expected}"));
        }
        assert_eq!(complete("/nowhere/at/all"), "/nowhere/at/all");
    }
}
