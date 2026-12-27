//! Content check of `jig export` and `jig git export`. Reads of a project (`cat`, `jig clone`, the
//! mirror behind `git-remote-jig`) are not checked.
//!
//! A project is checked only when the server holds `<home>/export-scan/<project>.txt`, or one for a
//! project it descends from by copies (also when a project in between no longer exists). The file
//! stays out of every trunk, so no change to a project edits its rules and the words it forbids are
//! never exported themselves.
//!
//! The file is UTF-8 with LF or CRLF line ends; a byte order mark is ignored. Each line is trimmed,
//! and a `#` at its start or after a space or tab begins a comment that runs to its end (so `C#` is a
//! word). What is left, if anything, is one rule:
//!
//! * `!<pattern>`: paths that skip the built-in checks (test fixtures);
//! * `+<text>`: an exception, a literal that no check sees (byte for byte, and only where it is not
//!   part of a longer name or address);
//! * anything else: a word or phrase that may not appear in a path, a content, a commit or a marker.
//!   Both sides are compared after NFKC and full case folding, without invisible code points.
//!
//! Built-in checks: home folders of macOS, e-mail addresses outside the example and reserved domains
//! and IPv4 addresses that are neither loopback, unspecified nor reserved for documentation.
//!
//! Contents are read as UTF-8, or as UTF-16 when they start with its byte order mark. Anything else is
//! searched as raw bytes, so what it compresses or encodes is not seen: the export lists those paths.
//! A word split across lines or files is not found either.

// lang:file

use jig_types::msg;
use std::borrow::Cow;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use jig_core::Glob;
use jig_store::ancestry;
use jig_types::{JigError, zone_key};
use unicode_normalization::UnicodeNormalization;

use crate::trunks::base_of;
use crate::util::Result;

/// Folder of the home that holds one rule file per checked project.
const DIR: &str = "export-scan";
/// Split so that this file passes its own check.
const HOMES: &str = concat!("/Us", "ers/");
const EXAMPLE_DOMAINS: [&str; 4] = ["example.com", "example.org", "example.net", "ejemplo.com"];
/// Top-level names that never reach a real mailbox.
const RESERVED_TOPS: [&str; 4] = ["invalid", "test", "example", "localhost"];
/// `icon@2x.png` is an image, not an address.
const IMAGE_TOPS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "svg"];

pub(crate) struct ExportScan {
    words: Vec<String>,
    exempt: Vec<Glob>,
    allowed: Vec<String>,
    /// The rule files that were read.
    pub(crate) files: Vec<PathBuf>,
}

impl ExportScan {
    /// The rules of `project` (an instance key: every trunk shares them) together with those of the
    /// projects it descends from, or `None` when none of them has a rule file.
    pub(crate) fn load(home: &Path, project: &str) -> Result<Option<ExportScan>> {
        let base = base_of(project);
        let mut names = vec![base.to_string()];
        names.extend(ancestry(home, base)?);
        let mut files = Vec::new();
        let mut text = String::new();
        for name in names {
            let file = home.join(DIR).join(format!("{name}.txt"));
            match std::fs::read_to_string(&file) {
                Ok(rules) => {
                    text.push_str(&rules);
                    text.push('\n');
                    files.push(file);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if files.is_empty() {
            return Ok(None);
        }
        let mut scan = ExportScan::parse(&text)?;
        scan.files = files;
        Ok(Some(scan))
    }

    fn parse(text: &str) -> Result<ExportScan> {
        let mut words = Vec::new();
        let mut exempt = Vec::new();
        let mut allowed = Vec::new();
        for line in text.lines() {
            // Several files are joined, so a byte order mark may start any line.
            let line = without_comment(line.trim_start_matches('\u{feff}')).trim();
            if let Some(pattern) = line.strip_prefix('!') {
                exempt.push(
                    Glob::new(pattern)
                        .map_err(|e| JigError::invalid(format!("{DIR}: {pattern}: {e}")))?,
                );
            } else if let Some(literal) = line.strip_prefix('+') {
                if !literal.is_empty() {
                    allowed.push(literal.to_string());
                }
            } else {
                let word = fold(line);
                if !word.is_empty() {
                    words.push(word);
                }
            }
        }
        Ok(ExportScan {
            words,
            exempt,
            allowed,
            files: Vec::new(),
        })
    }

    /// Why `path` with `content` may not leave, if it may not.
    pub(crate) fn find(&self, path: &str, content: &[u8]) -> Option<&'static str> {
        let (text, _) = decode(content);
        if let Some(why) = self.find_word(&text).or_else(|| self.find_word(path)) {
            return Some(why);
        }
        if self.exempt.iter().any(|g| g.matches(path)) {
            return None;
        }
        self.built_in(&text).or_else(|| self.built_in_name(path))
    }

    /// Every check on a text that leaves with an export and has no path: a commit message, a Git
    /// identity or a marker name.
    pub(crate) fn find_text(&self, text: &str) -> Option<&'static str> {
        self.find_word(text).or_else(|| self.built_in(text))
    }

    fn find_word(&self, text: &str) -> Option<&'static str> {
        let folded = fold(&self.without_allowed(text));
        self.words
            .iter()
            .any(|w| folded.contains(w.as_str()))
            .then_some(msg!(es: "palabra prohibida", en: "forbidden word").get())
    }

    fn built_in(&self, text: &str) -> Option<&'static str> {
        let text = self.without_allowed(text);
        if text.contains(HOMES) {
            Some(msg!(es: "ruta de una carpeta personal", en: "path of a personal folder").get())
        } else if has_email(&text) {
            Some(msg!(es: "correo", en: "email").get())
        } else if has_address(&text) {
            Some(msg!(es: "dirección IP", en: "IP address").get())
        } else {
            None
        }
    }

    /// The built-in checks on a path, where an address may be followed by an extension.
    fn built_in_name(&self, path: &str) -> Option<&'static str> {
        self.built_in(path).or_else(|| {
            let mut stem = path;
            while let Some((rest, end)) = stem.rsplit_once('.') {
                if end.is_empty() || !end.chars().all(|c| c.is_ascii_alphabetic()) {
                    break;
                }
                stem = rest;
                if has_address(stem) {
                    return Some(msg!(es: "dirección IP", en: "IP address").get());
                }
            }
            None
        })
    }

    /// `text` with every exception blanked out.
    fn without_allowed<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for literal in &self.allowed {
            if out.contains(literal.as_str()) {
                out = Cow::Owned(blank(&out, literal));
            }
        }
        out
    }
}

/// Whether `content` can be read whole as text (see the module docs).
pub(crate) fn is_text(content: &[u8]) -> bool {
    decode(content).1
}

/// The text of `content`, and whether all of it was readable as text.
fn decode(content: &[u8]) -> (Cow<'_, str>, bool) {
    match content {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => {
            let text = String::from_utf8_lossy(content);
            let whole = matches!(text, Cow::Borrowed(_)) && !content.contains(&0);
            (text, whole)
        }
    }
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> (Cow<'static, str>, bool) {
    let mut whole = bytes.len().is_multiple_of(2);
    let units = bytes.as_chunks::<2>().0.iter().map(|pair| unit(*pair));
    let text: String = char::decode_utf16(units)
        .map(|c| {
            c.unwrap_or_else(|_| {
                whole = false;
                char::REPLACEMENT_CHARACTER
            })
        })
        .collect();
    (Cow::Owned(text), whole)
}

/// NFKC, then full case folding without invisible code points.
fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    zone_key(&text.nfkc().collect::<String>())
}

fn without_comment(line: &str) -> &str {
    let mut after_space = true;
    for (at, c) in line.char_indices() {
        if c == '#' && after_space {
            return &line[..at];
        }
        after_space = c.is_whitespace();
    }
    line
}

/// `text` with each occurrence of `literal` that stands on its own replaced by a space.
fn blank(text: &str, literal: &str) -> String {
    let joins = |c: char| c.is_alphanumeric() || "_+-".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (at, found) in text.match_indices(literal) {
        let before = text[..at].chars().next_back();
        let mut after = text[at + found.len()..].chars();
        let glued_before = found.starts_with(char::is_alphanumeric)
            && before.is_some_and(|c| joins(c) || c == '.');
        let glued_after = found.ends_with(char::is_alphanumeric)
            && match after.next() {
                Some('.') => after.next().is_some_and(char::is_alphanumeric),
                next => next.is_some_and(joins),
            };
        if !glued_before && !glued_after {
            out.push_str(&text[copied..at]);
            out.push(' ');
            copied = at + found.len();
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn has_email(text: &str) -> bool {
    text.match_indices('@').any(|(at, _)| {
        let local = text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
        let rest = &text[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
            .unwrap_or(rest.len());
        let domain = rest[..end]
            .trim_end_matches(['.', '-'])
            .to_ascii_lowercase();
        let top_is_a_name = domain
            .rsplit_once('.')
            .is_some_and(|(_, top)| top.len() >= 2 && top.chars().all(|c| c.is_ascii_alphabetic()));
        let is_example = EXAMPLE_DOMAINS.iter().any(|d| {
            domain == *d
                || domain
                    .strip_suffix(*d)
                    .is_some_and(|sub| sub.ends_with('.'))
        });
        let is_reserved = domain.rsplit_once('.').is_some_and(|(name, top)| {
            RESERVED_TOPS.contains(&top)
                || (IMAGE_TOPS.contains(&top)
                    && name
                        .strip_suffix('x')
                        .is_some_and(|n| n.chars().all(|c| c.is_ascii_digit())))
        });
        local && top_is_a_name && !is_example && !is_reserved
    })
}

fn has_address(text: &str) -> bool {
    // A run glued to a letter (`v1.2.3.4`) splits into pieces that do not parse as an address.
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.'))
        .filter_map(|word| word.trim_matches('.').parse::<Ipv4Addr>().ok())
        .any(|a| !(a.is_loopback() || a.is_unspecified() || a.is_documentation()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_checked_everywhere_and_built_ins_only_outside_the_exempt_paths() {
        let scan = ExportScan::parse("# comment\n\nSecreto\n!tests/**\n").unwrap();
        assert!(scan.find("a.md", b"un SECRETO").is_some());
        assert!(scan.find("secreto.md", b"nada").is_some());
        assert!(scan.find("tests/a.rs", b"secreto").is_some());
        let mail = concat!("ana", "@", "correo.net");
        assert!(scan.find("a.md", mail.as_bytes()).is_some());
        assert!(scan.find("tests/a.rs", mail.as_bytes()).is_none());
        assert!(scan.find("a.md", b"limpio").is_none());
    }

    #[test]
    fn the_rules_file_may_have_a_mark_crlf_and_comments() {
        let text =
            "\u{feff}Secreto # why\r\nC# \r\n\t# only a comment\r\n+git@github.com # ssh\r\n";
        let scan = ExportScan::parse(text).unwrap();
        assert_eq!(scan.words, ["secreto", "c#"]);
        assert_eq!(scan.allowed, ["git@github.com"]);
        assert!(scan.find("a.md", b"git@github.com:org/repo.").is_none());
        let longer = concat!("git", "@", "github.company.net");
        assert!(scan.find("a.md", longer.as_bytes()).is_some());
    }

    #[test]
    fn words_match_across_case_and_normal_forms() {
        let scan = ExportScan::parse("Año\nstraße\nfino\n").unwrap();
        assert!(scan.find("a.md", "AN\u{303}O".as_bytes()).is_some());
        assert!(scan.find("a.md", "STRASSE".as_bytes()).is_some());
        assert!(scan.find("a.md", "\u{fb01}no".as_bytes()).is_some());
        assert!(scan.find("a.md", "fi\u{200b}no".as_bytes()).is_some());
    }

    #[test]
    fn utf16_is_read_and_compressed_bytes_are_reported_as_unread() {
        let scan = ExportScan::parse("secreto\n").unwrap();
        let mut le = vec![0xff, 0xfe];
        le.extend("un Secreto".encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xfe, 0xff];
        be.extend("un Secreto".encode_utf16().flat_map(u16::to_be_bytes));
        for content in [&le, &be] {
            assert!(scan.find("a.txt", content).is_some());
            assert!(is_text(content));
        }
        assert!(!is_text(&[0x1f, 0x8b, 0x08, 0x00, 0x00]));
        assert!(is_text(b"texto"));
    }

    #[test]
    fn file_names_are_checked_by_the_built_ins() {
        let scan = ExportScan::parse("").unwrap();
        let mail = concat!("notas/ana", "@", "correo.net.txt");
        assert!(scan.find(mail, b"").is_some());
        assert!(scan.find(concat!("logs/10.1", ".2.3.log"), b"").is_some());
        assert!(scan.find("img/icon@2x.png", b"").is_none());
        assert!(!has_email(
            "jig@jig.invalid a@b.test a@b.example a@b.localhost"
        ));
    }

    #[test]
    fn example_addresses_and_versions_pass() {
        assert!(!has_email(
            "ana@example.com, eva@sub.ejemplo.com, jig@1.2.3, @types"
        ));
        assert!(has_email(concat!("a.b", "@", "notexample.com.")));
        assert!(!has_address(
            "127.0.0.1 192.0.2.7 203.0.113.9 0.0.0.0 v1.2.3.4 1.2.3"
        ));
        assert!(has_address(concat!("host 10.1", ".2.3.")));
    }
}
