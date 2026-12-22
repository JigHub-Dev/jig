//! The pure checks of the acceptance (contract F3 §A.6): the verdict file, conflict marks and
//! which files are tests.

use std::path::Path;

use jig_core::Glob;
use serde::Deserialize;

use crate::types::CONFLICT_DIR;

/// What the resolver says it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// `resuelto`.
    Resolved,
    /// `contradictorio`: the two intents cannot both hold.
    Contradictory,
    /// `no puedo`.
    Cannot,
}

impl Verdict {
    /// The wire name (Spanish, as the resolver writes it).
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Resolved => "resuelto",
            Verdict::Contradictory => "contradictorio",
            Verdict::Cannot => "no puedo",
        }
    }
}

/// The parsed `verdict.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerdictFile {
    /// The verdict.
    pub verdict: Verdict,
    /// The resolver's explanation (may be empty).
    pub explanation: String,
}

#[derive(Deserialize)]
struct RawVerdict {
    verdict: String,
    #[serde(default)]
    explanation: String,
}

/// Reads `<root>/.jig/conflict/verdict.json`. `Err` carries why there is no usable verdict.
pub fn read_verdict(root: &Path) -> Result<VerdictFile, String> {
    read_verdict_at(&root.join(CONFLICT_DIR).join("verdict.json"))
}

/// Reads a verdict file wherever it is (the repairer keeps its own in `.jig/repair/`).
pub fn read_verdict_at(path: &Path) -> Result<VerdictFile, String> {
    let raw = std::fs::read(path).map_err(|_| "sin veredicto".to_string())?;
    let parsed: RawVerdict =
        serde_json::from_slice(&raw).map_err(|e| format!("veredicto ilegible: {e}"))?;
    let normalized = parsed
        .verdict
        .trim()
        .to_lowercase()
        .replace(['_', '-'], " ");
    let verdict = match normalized.as_str() {
        "resuelto" => Verdict::Resolved,
        "contradictorio" => Verdict::Contradictory,
        "no puedo" => Verdict::Cannot,
        other => return Err(format!("veredicto desconocido: {other:?}")),
    };
    let mut explanation = parsed.explanation.trim().to_string();
    if explanation.len() > 2000 {
        let mut end = 2000;
        while !explanation.is_char_boundary(end) {
            end -= 1;
        }
        explanation.truncate(end);
        explanation.push('…');
    }
    Ok(VerdictFile {
        verdict,
        explanation,
    })
}

fn lines_of(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
}

fn is_open_or_close(line: &[u8]) -> bool {
    let mark = |m: &[u8]| line.starts_with(m) && (line.len() == m.len() || line[m.len()] == b' ');
    mark(b"<<<<<<<") || mark(b">>>>>>>") || mark(b"|||||||")
}

/// Whether `content` still carries conflict marks the originals did not already have: a line
/// starting with `<<<<<<<`, `>>>>>>>` or `|||||||`, or more bare `=======` lines than any of the
/// `originals` (a Markdown heading underline is not a mark).
pub fn has_conflict_marks(content: &[u8], originals: &[&[u8]]) -> bool {
    let original_marks: Vec<&[u8]> = originals
        .iter()
        .flat_map(|o| lines_of(o))
        .filter(|l| is_open_or_close(l))
        .collect();
    if lines_of(content).any(|l| is_open_or_close(l) && !original_marks.contains(&l)) {
        return true;
    }
    let bare = |bytes: &[u8]| lines_of(bytes).filter(|l| *l == b"=======").count();
    let allowed = originals.iter().map(|o| bare(o)).max().unwrap_or(0);
    bare(content) > allowed
}

/// The patterns that say a path is a test file, unless the project overrides them.
pub fn default_test_globs() -> Vec<Glob> {
    const PATTERNS: [&str; 20] = [
        "**/*_test.go",
        "**/*_test.rs",
        "**/tests/**",
        "**/test/**",
        "**/__tests__/**",
        "**/*.test.ts",
        "**/*.test.tsx",
        "**/*.test.js",
        "**/*.test.jsx",
        "**/*.test.mjs",
        "**/*.spec.ts",
        "**/*.spec.tsx",
        "**/*.spec.js",
        "**/*.spec.jsx",
        "**/test_*.py",
        "**/*_test.py",
        "**/*Test.java",
        "**/*Tests.swift",
        "**/e2e/**",
        "tests/**",
    ];
    PATTERNS
        .iter()
        .map(|p| Glob::new(p).expect("built-in test pattern"))
        .collect()
}

/// The paths among `paths` that match one of `globs`.
pub fn test_paths<'a>(paths: impl IntoIterator<Item = &'a str>, globs: &[Glob]) -> Vec<String> {
    paths
        .into_iter()
        .filter(|p| globs.iter().any(|g| g.matches(p)))
        .map(str::to_string)
        .collect()
}

/// `s` as one shell word (single quotes; embedded quotes escaped).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `template` with `{files}` replaced by the quoted paths.
pub fn expand_files(template: &str, files: &[String]) -> String {
    let list: Vec<String> = files.iter().map(|f| shell_quote(f)).collect();
    template.replace("{files}", &list.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_are_found_unless_the_originals_had_them() {
        let clean = b"fn a() {}\n";
        assert!(!has_conflict_marks(clean, &[clean]));
        let marked = b"x\n<<<<<<< mine\na\n||||||| base\nb\n=======\nc\n>>>>>>> theirs\n";
        assert!(has_conflict_marks(marked, &[b"x\n"]));
        assert!(has_conflict_marks(b"a\n>>>>>>> theirs\n", &[b""]));
        assert!(has_conflict_marks(b"a\r\n<<<<<<<\r\nb\r\n", &[b""]));
        // A file that legitimately documents the marks keeps them.
        assert!(!has_conflict_marks(marked, &[marked]));
        // A Markdown setext heading is not a mark; a new bare line of equals signs is.
        let md = b"Title\n=======\ntext\n";
        assert!(!has_conflict_marks(md, &[md]));
        assert!(has_conflict_marks(
            b"Title\n=======\ntext\n=======\n",
            &[md]
        ));
        // Seven characters inside a longer run are not marks.
        assert!(!has_conflict_marks(b"<<<<<<<<< x\n", &[b""]));
    }

    #[test]
    fn verdicts_are_read_leniently_and_strictly_enough() {
        let dir = tempfile::tempdir().unwrap();
        let cdir = dir.path().join(CONFLICT_DIR);
        std::fs::create_dir_all(&cdir).unwrap();
        assert_eq!(read_verdict(dir.path()), Err("sin veredicto".into()));
        let put = |s: &str| std::fs::write(cdir.join("verdict.json"), s).unwrap();
        put(r#"{"verdict":"Resuelto","explanation":" unió ambos "}"#);
        let v = read_verdict(dir.path()).unwrap();
        assert_eq!(
            (v.verdict, v.explanation.as_str()),
            (Verdict::Resolved, "unió ambos")
        );
        put(r#"{"verdict":"no_puedo"}"#);
        assert_eq!(read_verdict(dir.path()).unwrap().verdict, Verdict::Cannot);
        put(r#"{"verdict":"CONTRADICTORIO","explanation":"x"}"#);
        assert_eq!(
            read_verdict(dir.path()).unwrap().verdict,
            Verdict::Contradictory
        );
        put(r#"{"verdict":"quizá"}"#);
        assert!(
            read_verdict(dir.path())
                .unwrap_err()
                .contains("desconocido")
        );
        put("no es json");
        assert!(read_verdict(dir.path()).unwrap_err().contains("ilegible"));
    }

    #[test]
    fn test_files_are_recognised_by_convention() {
        let globs = default_test_globs();
        let found = test_paths(
            [
                "src/a.rs",
                "src/a_test.go",
                "tests/api.rs",
                "crates/x/tests/it.rs",
                "web/app/page.test.tsx",
                "web/app/page.tsx",
                "pkg/test_util.py",
                "docs/guide.md",
            ],
            &globs,
        );
        assert_eq!(
            found,
            vec![
                "src/a_test.go",
                "tests/api.rs",
                "crates/x/tests/it.rs",
                "web/app/page.test.tsx",
                "pkg/test_util.py"
            ]
        );
    }

    #[test]
    fn files_are_quoted_for_the_shell() {
        assert_eq!(shell_quote("a b'c"), "'a b'\\''c'");
        assert_eq!(
            expand_files("run {files} --x", &["a.rs".into(), "b c.rs".into()]),
            "run 'a.rs' 'b c.rs' --x"
        );
    }
}
