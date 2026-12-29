//! No text for people in Spanish only, in what is already in both languages.
//!
//! A source file is checked whole (up to its tests) when it has a line `// lang:file`, and between
//! `// lang:begin` and `// lang:end` otherwise. There, a string literal that reads as Spanish must be
//! the `es:` of a `msg!` or a `tr!`, and an `en:` literal carries no Spanish letters. A line that ends
//! in `// lang:data` holds a data value, not a text for people, and is not checked.

use std::path::{Path, PathBuf};

const SPANISH_LETTERS: &str = "áéíóúñÁÉÍÓÚÑ¿¡«»";
const SPANISH_WORDS: [&str; 30] = [
    "el",
    "la",
    "los",
    "las",
    "un",
    "una",
    "del",
    "de",
    "que",
    "con",
    "para",
    "por",
    "sin",
    "tu",
    "tus",
    "ya",
    "hay",
    "se",
    "lo",
    "carpeta",
    "archivo",
    "archivos",
    "cambio",
    "cambios",
    "tronco",
    "proyecto",
    "siguiente",
    "paso",
    "repite",
    "servidor",
];

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

/// The parts of `text` that are checked, each with its first line.
fn regions(text: &str) -> Vec<(usize, String)> {
    let whole = text.lines().any(|l| l.trim() == "// lang:file");
    let mut found = Vec::new();
    let mut open: Option<(usize, String)> = whole.then(|| (1, String::new()));
    for (i, line) in text.lines().enumerate() {
        match line.trim() {
            "// lang:begin" if !whole => open = Some((i + 2, String::new())),
            "// lang:end" if !whole => found.extend(open.take()),
            "#[cfg(test)]" if whole => break,
            _ => {
                if let Some((_, body)) = &mut open {
                    // Kept as an empty line so that the line numbers still match.
                    if !line.trim_end().ends_with("// lang:data") {
                        body.push_str(line);
                    }
                    body.push('\n');
                }
            }
        }
    }
    found.extend(open);
    found
}

/// The string literals of `code`, each with its line in it and the code just before it.
fn literals(code: &str) -> Vec<(usize, String, String)> {
    let c: Vec<char> = code.chars().collect();
    let at = |i: usize| c.get(i).copied().unwrap_or('\0');
    let mut found = Vec::new();
    let mut before = String::new();
    let (mut i, mut line) = (0, 0);
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
        }
        if ch == '/' && at(i + 1) == '/' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            continue;
        }
        let raw = ch == 'r' && (at(i + 1) == '"' || at(i + 1) == '#');
        if ch == '"' || raw {
            let mut hashes = 0;
            if raw {
                i += 1;
                while at(i) == '#' {
                    hashes += 1;
                    i += 1;
                }
            }
            i += 1;
            let start = line;
            let mut text = String::new();
            while i < c.len() {
                if !raw && c[i] == '\\' {
                    if at(i + 1) == '\n' {
                        line += 1;
                    }
                    text.push(' ');
                    i += 2;
                    continue;
                }
                if c[i] == '"' && (1..=hashes).all(|k| at(i + k) == '#') {
                    break;
                }
                if c[i] == '\n' {
                    line += 1;
                }
                text.push(c[i]);
                i += 1;
            }
            i += 1 + hashes;
            found.push((start, before.trim_end().to_string(), text));
            before.clear();
            continue;
        }
        // A char literal, so that '"' does not open a string; a lifetime has no closing quote.
        if ch == '\'' && (at(i + 1) == '\\' || at(i + 2) == '\'') {
            i += 2;
            while i < c.len() && c[i] != '\'' {
                i += 1;
            }
            i += 1;
            continue;
        }
        before.push(ch);
        i += 1;
    }
    found
}

fn is_field(before: &str, name: &str) -> bool {
    before
        .strip_suffix(name)
        .is_some_and(|rest| !rest.ends_with(|c: char| c.is_alphanumeric() || c == '_'))
}

fn reads_spanish(text: &str) -> bool {
    // The name of a git object: its letters are no words.
    if matches!(text.len(), 40 | 64) && text.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    text.contains(|c: char| SPANISH_LETTERS.contains(c))
        || text
            .split(|c: char| !c.is_alphabetic())
            .any(|w| SPANISH_WORDS.contains(&w.to_lowercase().as_str()))
}

#[test]
fn what_is_in_both_languages_has_no_text_in_spanish_only() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).unwrap().flatten() {
        sources(&entry.path().join("src"), &mut files);
    }
    let (mut checked, mut wrong) = (0, Vec::new());
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (first, region) in regions(&text) {
            checked += 1;
            for (line, before, literal) in literals(&region) {
                let place = format!("{}:{}", file.display(), first + line);
                if is_field(&before, "en:") {
                    if literal.contains(|c: char| SPANISH_LETTERS.contains(c)) {
                        wrong.push(format!("{place}: Spanish inside en: {literal:?}"));
                    }
                } else if !is_field(&before, "es:") && reads_spanish(&literal) {
                    wrong.push(format!("{place}: outside msg!/tr!: {literal:?}"));
                }
            }
        }
    }
    assert!(checked >= 3, "the markers were not found");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
