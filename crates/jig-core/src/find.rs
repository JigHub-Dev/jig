//! What `[scan]` finds in the content of a file or in a text of a change.

use regex::bytes::Regex;

use crate::Glob;
use crate::personal::{homes, mails, public_ips};
use crate::review::{Action, AllowSetting, Effective};
use crate::secrets::{secrets, utf16};

/// The first thing of one class that no `[[scan.allow]]` admits; the value found is not kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// `keys`, `email`, `ip`, `home` or the name of a pattern.
    pub class: String,
    /// What the rule of that class does.
    pub action: Action,
    /// The line, from 1.
    pub line: usize,
}

/// The rules in force, ready to look at many contents.
pub struct Finder<'a> {
    scan: &'a Effective,
    patterns: Vec<(&'a str, Action, Regex)>,
}

impl<'a> Finder<'a> {
    /// A pattern that does not compile finds nothing: `[scan]` is validated when it is read.
    pub fn new(scan: &'a Effective) -> Finder<'a> {
        let patterns = scan
            .pattern
            .iter()
            .filter(|p| p.action != Action::Off)
            .filter_map(|p| Some((p.name.as_str(), p.action, Regex::new(&p.regex).ok()?)))
            .collect();
        Finder { scan, patterns }
    }

    /// Looks in `bytes`, the content of the file at `path` or a text (`path` `None`, where no
    /// exception applies). `keys` is what to do with keys, which the caller may want looked for even
    /// when the rule is off. Personal data and patterns are not looked for in binary content.
    pub fn find(&self, keys: Action, path: Option<&str>, bytes: &[u8]) -> Vec<Finding> {
        let decoded = utf16(bytes);
        let text = decoded.as_deref().unwrap_or(bytes);
        let mut out = Vec::new();
        let mut first = |class: &str, action: Action, found: &mut dyn Iterator<Item = &[u8]>| {
            if action == Action::Off {
                return;
            }
            let admitted: Vec<&AllowSetting> = self
                .scan
                .allow
                .iter()
                .filter(|a| {
                    a.class == class
                        && path.is_some_and(|path| {
                            Glob::new(&a.path).is_ok_and(|g| g.matches_exact(path))
                        })
                })
                .collect();
            // An exception without a value admits the file whole.
            if admitted.iter().any(|a| a.value.is_none()) {
                return;
            }
            let values: Vec<regex::Regex> = admitted
                .iter()
                .filter_map(|a| regex::Regex::new(a.value.as_deref()?).ok())
                .collect();
            // `find` cannot be called on a trait object: walk it by hand.
            let mut hit = None;
            for candidate in found {
                let shown = String::from_utf8_lossy(candidate);
                if !values.iter().any(|v| v.is_match(&shown)) {
                    hit = Some(candidate);
                    break;
                }
            }
            let Some(value) = hit else {
                return;
            };
            // What is found are slices of `text`.
            let at = value.as_ptr() as usize - text.as_ptr() as usize;
            out.push(Finding {
                class: class.to_string(),
                action,
                line: 1 + text[..at].iter().filter(|b| **b == b'\n').count(),
            });
        };
        first("keys", keys, &mut secrets(text).map(|(_, found)| found));
        if !text.contains(&0) {
            first("email", self.scan.email, &mut mails(text));
            first("ip", self.scan.ip, &mut public_ips(text));
            first("home", self.scan.home, &mut homes(text));
            for (name, action, pattern) in &self.patterns {
                first(
                    name,
                    *action,
                    &mut pattern.find_iter(text).map(|m| m.as_bytes()),
                );
            }
        }
        out
    }

    /// Whether the rule of any content class is on.
    pub fn looks(&self) -> bool {
        let scan = self.scan;
        [scan.keys_content, scan.email, scan.ip, scan.home]
            .iter()
            .any(|a| *a != Action::Off)
            || !self.patterns.is_empty()
    }
}

/// The private words of a person, one per line of their list; `#` starts a comment and a line
/// `!warn` makes the list warn instead of block. They never leave the machine.
#[derive(Debug, Default)]
pub struct Words {
    list: Vec<(usize, String)>,
    warns: bool,
}

impl Words {
    /// The list as written in its file.
    pub fn parse(text: &str) -> Words {
        let mut words = Words::default();
        for (i, line) in text.lines().map(str::trim).enumerate() {
            if line == "!warn" {
                words.warns = true;
            } else if !line.is_empty() && !line.starts_with('#') {
                words.list.push((i + 1, line.to_lowercase()));
            }
        }
        words
    }

    /// Whether there is nothing to look for.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// What a match does.
    pub fn action(&self) -> Action {
        match self.warns {
            true => Action::Warn,
            false => Action::Block,
        }
    }

    /// The first word of the list written in a text: its line in the list and its line in the text.
    /// Binary content is not looked at.
    pub fn find(&self, bytes: &[u8]) -> Option<(usize, usize)> {
        if self.list.is_empty() {
            return None;
        }
        let decoded = utf16(bytes);
        let text = decoded.as_deref().unwrap_or(bytes);
        if text.contains(&0) {
            return None;
        }
        let text = String::from_utf8_lossy(text).to_lowercase();
        self.list
            .iter()
            .find_map(|(listed, word)| Some((*listed, line_of_word(&text, word)?)))
    }
}

/// The line where the first of `names` is written as whole words, whatever its case.
pub fn named(text: &str, names: &[&str]) -> Option<usize> {
    let text = text.to_lowercase();
    names
        .iter()
        .map(|name| name.trim().to_lowercase())
        // Shorter than this it would match ordinary words.
        .filter(|name| name.chars().count() >= 3)
        .find_map(|name| line_of_word(&text, &name))
}

fn line_of_word(text: &str, word: &str) -> Option<usize> {
    let (at, _) = text.match_indices(word).find(|(at, found)| {
        !text[..*at].ends_with(char::is_alphanumeric)
            && !text[at + found.len()..].starts_with(char::is_alphanumeric)
    })?;
    Some(1 + text[..at].matches('\n').count())
}
