//! Reads the sources: an error that writes a path of this disk says so with `.server_path(…)`, so
//! that the network can replace it. A heuristic: it sees an error built with `.display()`,
//! `to_string_lossy()` or `{dir:?}` in its own parentheses, not a path formatted beforehand.

use std::path::{Path, PathBuf};

const CRATES: [&str; 4] = ["jig-server", "jig-store", "jig-scan", "jig-git"];

const BUILDERS: [&str; 10] = [
    "JigError::invalid(",
    "JigError::not_found(",
    "JigError::new(",
    "JigError::corrupt(",
    "JigError::internal(",
    "git_err(",
    "refused(",
    "invalid(",
    "busy(",
    "bad(",
];

const PATH_NAMES: [&str; 10] = [
    "home", "work", "temp", "tmp", "dir", "dest", "root", "repo", "path", "file",
];

/// `(file, a piece of the call)`: errors that never leave by the network, or that write a path of a
/// configuration or a manifest and not of this disk.
const ALLOWED: [(&str, &str); 6] = [
    ("jig-server/src/server.rs", "ya hay un jigd usando"),
    ("jig-server/src/settings.rs", "sandbox_write: ruta inválida"),
    ("jig-server/src/net/config.rs", "no se pudo leer"),
    (
        "jig-store/src/backup.rs",
        "nombra una carpeta que un respaldo no lleva",
    ),
    // Said when a server starts on this machine, before it listens.
    (
        "jig-store/src/backup_unfinished.rs",
        "hay una restauración sin terminar sobre",
    ),
    (
        "jig-store/src/backup_unfinished.rs",
        "hay una restauración sin terminar junto a",
    ),
];

/// The index after the `)` that closes the `(` at `open`, skipping strings, characters and comments.
fn close(text: &[u8], open: usize) -> usize {
    let (mut i, mut depth) = (open, 0usize);
    while i < text.len() {
        match text[i] {
            b'"' => {
                i += 1;
                while i < text.len() && text[i] != b'"' {
                    i += if text[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if text.get(i + 1) == Some(&b'/') => {
                while i < text.len() && text[i] != b'\n' {
                    i += 1;
                }
            }
            b'\'' if text.get(i + 2) == Some(&b'\'') => i += 2,
            b'\'' if text.get(i + 1) == Some(&b'\\') => i += 3,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    text.len()
}

/// The index after the methods called on what ends at `end`.
fn chain(text: &[u8], mut end: usize) -> usize {
    loop {
        let mut i = end;
        while text.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if text.get(i) != Some(&b'.') {
            return end;
        }
        i += 1;
        while text
            .get(i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            i += 1;
        }
        if text.get(i) != Some(&b'(') {
            return end;
        }
        end = close(text, i);
    }
}

fn writes_a_path(call: &str) -> bool {
    call.contains(".display()")
        || call.contains("to_string_lossy()")
        || call.split('{').skip(1).any(|part| {
            part.split_once(":?}")
                .is_some_and(|(name, _)| PATH_NAMES.iter().any(|p| name.starts_with(p)))
        })
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.contains("test") {
            continue;
        }
        if path.is_dir() {
            sources(&path, out);
        } else if name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[test]
fn every_error_that_writes_a_path_of_this_disk_marks_it() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for name in CRATES {
        sources(&crates.join(name).join("src"), &mut files);
    }
    let mut unmarked = Vec::new();
    for file in files {
        let whole = std::fs::read_to_string(&file).unwrap();
        let code = whole.split("#[cfg(test)]\nmod ").next().unwrap();
        let shown = file.strip_prefix(crates).unwrap().to_str().unwrap();
        for builder in BUILDERS {
            for (at, _) in code.match_indices(builder) {
                let before = &code[..at];
                // Its definition, or the end of a longer name.
                if before.ends_with("fn ")
                    || before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let end = close(code.as_bytes(), at + builder.len() - 1);
                let call = &code[at..end];
                let allowed = ALLOWED
                    .iter()
                    .any(|(f, piece)| *f == shown && call.contains(piece));
                if writes_a_path(call)
                    && !allowed
                    && !code[end..chain(code.as_bytes(), end)].contains(".server_path(")
                {
                    let line = before.matches('\n').count() + 1;
                    unmarked.push(format!("{shown}:{line}"));
                }
            }
        }
    }
    assert!(
        unmarked.is_empty(),
        "errors that write a path without .server_path(…): {unmarked:#?}"
    );
}
