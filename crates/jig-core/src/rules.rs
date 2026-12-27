//! Rules by file type and the [`RuleMerger`] that applies them (contract F2 §A.3, §A.4, §A.5).

// lang:file

use jig_types::tr;
use std::collections::BTreeMap;

use jig_types::{Entry, Hash, Manifest, RelPath};

use crate::glob::Glob;
use crate::jsonkeys::{KeysMerge, merge_keys};
use crate::lines::{Merge3, merge3_lines, merge3_lines_union};
use crate::merge::{ConflictInfo, ContentMerge, ContentMerger};
use crate::sequence::{self, OnDuplicate, SequenceOutcome, SequenceRule};
use crate::setlines::merge_set_lines;

/// Default of [`RuleSet::max_bytes`]: 4 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Bytes at the start of a file searched for a NUL (binary) or a generated-file mark.
const SNIFF_BINARY: usize = 8192;
const SNIFF_GENERATED: usize = 2048;
/// Files above this size are not merged by `keys`, `set-lines` or `union` even when `max_bytes`
/// allows more: those rules read the whole file into structures, so the size is capped to keep the
/// batch leader (which joins every change under the project's gate) from stalling on a hostile or
/// accidental huge file. Above it the path is a file conflict, never a wait (review RA6).
pub const STRUCTURED_MAX_BYTES: u64 = 1024 * 1024;

/// What to do with a path both sides changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    /// Three-way merge by lines.
    Lines,
    /// No content merge: a file conflict.
    None,
    /// Take the trunk's version and run the command (when there is one).
    Regenerate(Option<String>),
    /// JSON merge by key.
    Keys,
    /// Union of line sets.
    SetLines,
    /// Three-way merge by lines that also keeps both sides' insertions at the same point.
    Union,
}

impl Rule {
    /// The name used in reports and in `jig.toml`.
    pub fn name(&self) -> &'static str {
        match self {
            Rule::Lines => "lines",
            Rule::None => "none",
            Rule::Regenerate(_) => "regenerate",
            Rule::Keys => "keys",
            Rule::SetLines => "set-lines",
            Rule::Union => "union",
        }
    }
}

/// A rule bound to the paths it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSpec {
    /// Path patterns; any of them matching selects the rule.
    pub globs: Vec<Glob>,
    /// The rule.
    pub rule: Rule,
}

/// The compiled rules of a project: its own first, then the factory ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSet {
    /// Ordered rules; the first whose pattern matches wins.
    pub rules: Vec<RuleSpec>,
    /// Numbered-file sets.
    pub sequences: Vec<SequenceRule>,
    /// Files larger than this are never merged by content.
    pub max_bytes: u64,
}

fn globs(patterns: &[&str]) -> Vec<Glob> {
    patterns
        .iter()
        .map(|p| Glob::new(p).expect("factory pattern is valid"))
        .collect()
}

impl RuleSet {
    /// The factory rules alone (contract F2 §A.4.1).
    pub fn factory() -> RuleSet {
        RuleSet::with_factory(Vec::new(), Vec::new(), DEFAULT_MAX_BYTES)
    }

    /// The project's rules followed by the factory ones.
    pub fn with_factory(
        mut rules: Vec<RuleSpec>,
        mut sequences: Vec<SequenceRule>,
        max_bytes: u64,
    ) -> RuleSet {
        rules.push(RuleSpec {
            globs: globs(&[
                "**/Cargo.lock",
                "**/pnpm-lock.yaml",
                "**/package-lock.json",
                "**/yarn.lock",
                "**/go.sum",
                "**/poetry.lock",
                "**/Gemfile.lock",
                "**/composer.lock",
                "**/*.gen.go",
                "**/*.pb.go",
            ]),
            rule: Rule::Regenerate(None),
        });
        rules.push(RuleSpec {
            globs: globs(&[
                "**/messages/**/*.json",
                "**/locales/**/*.json",
                "**/locale/**/*.json",
                "**/i18n/**/*.json",
                "**/translations/**/*.json",
                "**/lang/*.json",
            ]),
            rule: Rule::Keys,
        });
        rules.push(RuleSpec {
            globs: globs(&[
                "**/.gitignore",
                "**/.ignore",
                "**/.jigignore",
                "**/.dockerignore",
                "**/.npmignore",
                "**/*.dic",
            ]),
            rule: Rule::SetLines,
        });
        sequences.push(SequenceRule {
            globs: globs(&["**/migrations/*.sql"]),
            on_duplicate: OnDuplicate::Renumber,
        });
        RuleSet {
            rules,
            sequences,
            max_bytes,
        }
    }

    /// The rule the patterns select for `path`, if any pattern matches.
    pub fn by_path(&self, path: &str) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|spec| spec.globs.iter().any(|g| g.matches(path)))
            .map(|spec| &spec.rule)
    }
}

/// Where merged contents are read from and written to (the project's blob store).
pub trait Blobs {
    /// The bytes of a stored content, or `None` if it cannot be read.
    fn read(&self, hash: &Hash) -> Option<Vec<u8>>;
    /// Stores `bytes` and returns their hash, or `None` if it cannot be stored.
    fn put(&self, bytes: &[u8]) -> Option<Hash>;
}

/// The F2 merger: applies the [`RuleSet`] to every path both sides changed.
pub struct RuleMerger<'a> {
    rules: &'a RuleSet,
    blobs: &'a dyn Blobs,
}

impl<'a> RuleMerger<'a> {
    /// A merger over `rules` reading and writing contents through `blobs`.
    pub fn new(rules: &'a RuleSet, blobs: &'a dyn Blobs) -> Self {
        RuleMerger { rules, blobs }
    }
}

fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(SNIFF_BINARY)].contains(&0)
}

/// Whether the head of the file carries a "generated" mark in a comment line (review RA11: prose
/// such as "DO NOT EDIT THIS SECTION" in a README is not a generated file).
pub fn looks_generated(data: &[u8]) -> bool {
    const LEADERS: [&str; 7] = ["//", "#", "/*", "*", "--", "<!--", ";"];
    let head = &data[..data.len().min(SNIFF_GENERATED)];
    let text = String::from_utf8_lossy(head);
    text.lines().any(|line| {
        let line = line.trim_start();
        LEADERS.iter().any(|l| line.starts_with(l))
            && ["Code generated", "DO NOT EDIT", "@generated"]
                .iter()
                .any(|mark| line.contains(mark))
    })
}

/// Three-way merge of the permission bits; `None` when the two sides disagree about a change.
fn merge_exec(base: Option<u32>, mine: u32, theirs: u32) -> Option<u32> {
    if mine == theirs {
        Some(mine)
    } else if base == Some(mine) {
        Some(theirs)
    } else if base == Some(theirs) {
        Some(mine)
    } else {
        None
    }
}

fn file_exec(entry: &Entry) -> Option<u32> {
    entry.file_mode()
}

impl RuleMerger<'_> {
    fn load(&self, entry: Option<&Entry>) -> Option<Vec<u8>> {
        match entry {
            Some(e) => self.blobs.read(&e.hash),
            None => Some(Vec::new()),
        }
    }

    fn joined(&self, bytes: &[u8], mode: u32, rule: &str) -> ContentMerge {
        match self.blobs.put(bytes) {
            Some(hash) => ContentMerge::Joined {
                entry: Entry::file_with_mode(mode, hash, bytes.len() as u64),
                rule: rule.to_string(),
            },
            None => ContentMerge::NoMerge,
        }
    }

    fn lines(
        &self,
        configured: &str,
        fallback: Option<&str>,
        (base, mine, theirs): (&[u8], &[u8], &[u8]),
        executable: u32,
    ) -> ContentMerge {
        let union = configured == "union";
        let merged = if union {
            merge3_lines_union(base, mine, theirs)
        } else {
            merge3_lines(base, mine, theirs)
        };
        match merged {
            Merge3::Clean(bytes) => {
                self.joined(&bytes, executable, if union { "union" } else { "lines" })
            }
            Merge3::Conflict(hunks) => ContentMerge::Conflict(ConflictInfo {
                rule: configured.to_string(),
                fallback: fallback.map(str::to_string),
                hunks,
                keys: Vec::new(),
                note: None,
            }),
        }
    }
}

impl ContentMerger for RuleMerger<'_> {
    fn merge(
        &self,
        path: &RelPath,
        base: Option<&Entry>,
        mine: Option<&Entry>,
        theirs: Option<&Entry>,
    ) -> ContentMerge {
        let by_path = self.rules.by_path(path.as_str());
        if let Some(Rule::Regenerate(command)) = by_path {
            return regenerate(command.as_deref());
        }
        // Without both sides present only a generated file has a way out (take the trunk's).
        let (Some(mine_e), Some(theirs_e)) = (mine, theirs) else {
            let present = mine.or(theirs);
            if let Some(content) = present.and_then(|e| self.load(Some(e)))
                && by_path.is_none()
                && looks_generated(&content)
            {
                return regenerate(None);
            }
            return ContentMerge::NoMerge;
        };
        let (Some(me), Some(te)) = (file_exec(mine_e), file_exec(theirs_e)) else {
            return ContentMerge::NoMerge;
        };
        if let Some(b) = base
            && file_exec(b).is_none()
        {
            return ContentMerge::NoMerge;
        }
        let limit = self.rules.max_bytes;
        if [base, mine, theirs]
            .iter()
            .flatten()
            .any(|e| e.size > limit)
        {
            return ContentMerge::NoMerge;
        }
        let Some(executable) = merge_exec(base.and_then(file_exec), me, te) else {
            return ContentMerge::NoMerge;
        };
        let (Some(b), Some(m), Some(t)) = (
            self.load(base),
            self.load(Some(mine_e)),
            self.load(Some(theirs_e)),
        ) else {
            return ContentMerge::NoMerge;
        };
        if is_binary(&b) || is_binary(&m) || is_binary(&t) {
            return ContentMerge::NoMerge;
        }
        let rule = match by_path {
            Some(rule) => rule.clone(),
            None if looks_generated(&m) || looks_generated(&t) => Rule::Regenerate(None),
            None => Rule::Lines,
        };
        let structured = matches!(rule, Rule::Keys | Rule::SetLines | Rule::Union);
        if structured
            && [base, mine, theirs]
                .iter()
                .flatten()
                .any(|e| e.size > STRUCTURED_MAX_BYTES)
        {
            return ContentMerge::NoMerge;
        }
        match rule {
            Rule::None => ContentMerge::NoMerge,
            Rule::Regenerate(command) => regenerate(command.as_deref()),
            Rule::Lines => self.lines("lines", None, (&b, &m, &t), executable),
            Rule::Union => self.lines("union", None, (&b, &m, &t), executable),
            Rule::Keys => match merge_keys(&b, &m, &t) {
                KeysMerge::Clean(bytes) => self.joined(&bytes, executable, "keys"),
                KeysMerge::Conflict(keys) => ContentMerge::Conflict(ConflictInfo {
                    rule: "keys".into(),
                    fallback: None,
                    hunks: Vec::new(),
                    keys,
                    note: None,
                }),
                KeysMerge::Unfit => self.lines("keys", Some("lines"), (&b, &m, &t), executable),
            },
            Rule::SetLines => match merge_set_lines(&b, &m, &t) {
                Some(bytes) => self.joined(&bytes, executable, "set-lines"),
                None => self.lines("set-lines", Some("lines"), (&b, &m, &t), executable),
            },
        }
    }

    fn after_merge(
        &self,
        base: &Manifest,
        mine: &Manifest,
        theirs: &Manifest,
        merged: &mut BTreeMap<RelPath, Entry>,
    ) -> SequenceOutcome {
        sequence::apply(&self.rules.sequences, base, mine, theirs, merged)
    }
}

fn regenerate(command: Option<&str>) -> ContentMerge {
    match command {
        Some(command) => ContentMerge::Regenerate {
            command: command.to_string(),
        },
        None => ContentMerge::Conflict(ConflictInfo {
            rule: "regenerate".into(),
            fallback: None,
            hunks: Vec::new(),
            keys: Vec::new(),
            note: Some(
                tr!(es: "archivo generado o de versiones y sin comando de regeneración declarado en [[merge.rules]]; si no es un archivo generado, declara para su ruta una regla `lines` en [[merge.rules]]", en: "generated or version file with no regeneration command declared in [[merge.rules]]; if it is not a generated file, declare a `lines` rule for its path in [[merge.rules]]"),
            ),
        }),
    }
}
