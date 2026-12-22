use serde::{Deserialize, Serialize};
use std::fmt;

use crate::dossier::Dossier;
use crate::hash::Hash;
use crate::path::RelPath;

/// Trunk sequence number, shown as `@N`; `0` is the empty project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TxId(pub u64);

impl TxId {
    /// The id that follows this one.
    pub fn next(self) -> TxId {
        TxId(self.0 + 1)
    }
}

impl fmt::Display for TxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}", self.0)
    }
}

/// What a manifest entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    /// A regular file, optionally executable.
    File {
        /// Whether the owner-execute bit is set.
        executable: bool,
    },
    /// A symbolic link; the entry hash is the hash of the target path bytes.
    Symlink,
    /// A directory with nothing in it (directories that hold entries are implied by their paths and
    /// never appear). The hash is [`EntryKind::DIR_HASH`] and the size 0.
    Dir,
}

impl EntryKind {
    /// The content hash every [`EntryKind::Dir`] entry carries (the hash of no bytes).
    pub const DIR_HASH: Hash = Hash([
        0xaf, 0x13, 0x49, 0xb9, 0xf5, 0xf9, 0xa1, 0xa6, 0xa0, 0x40, 0x4d, 0xea, 0x36, 0xdc, 0xc9,
        0x49, 0x9b, 0xcb, 0x25, 0xc9, 0xad, 0xc1, 0x12, 0xb7, 0xcc, 0x9a, 0x93, 0xca, 0xe4, 0x1f,
        0x32, 0x62,
    ]);
}

/// One file or symlink in a manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Entry {
    /// File or symlink.
    pub kind: EntryKind,
    /// BLAKE3 of the content (file bytes or symlink target bytes).
    pub hash: Hash,
    /// Content size in bytes.
    pub size: u64,
    /// The exact permission bits (`st_mode & 0o7777`) of a file, only when they are not the plain
    /// `0o644` / `0o755` its executable bit implies (so older manifests, and every ordinary file, keep
    /// the same bytes and hash). Always `None` for symlinks and directories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u16>,
}

impl Entry {
    /// An entry for an empty directory.
    pub fn empty_dir() -> Entry {
        Entry {
            kind: EntryKind::Dir,
            hash: EntryKind::DIR_HASH,
            size: 0,
            mode: None,
        }
    }

    /// A regular file with exactly these permission bits (the executable bit is derived from them).
    pub fn file_with_mode(mode: u32, hash: Hash, size: u64) -> Entry {
        let mode = (mode & 0o7777) as u16;
        let executable = mode & 0o100 != 0;
        let plain = if executable { 0o755 } else { 0o644 };
        Entry {
            kind: EntryKind::File { executable },
            hash,
            size,
            mode: (mode != plain).then_some(mode),
        }
    }

    /// The exact permission bits a regular file should have on disk; `None` for other kinds.
    pub fn file_mode(&self) -> Option<u32> {
        match self.kind {
            EntryKind::File { executable } => Some(
                self.mode
                    .map_or(if executable { 0o755 } else { 0o644 }, u32::from),
            ),
            _ => None,
        }
    }
}

/// What happened to one path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOp {
    /// The path was created.
    Add(Entry),
    /// The path changed from one entry to another.
    Modify {
        /// Entry before the change.
        from: Entry,
        /// Entry after the change.
        to: Entry,
    },
    /// The path was removed.
    Delete(Entry),
}

/// A change to one path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// Affected path.
    pub path: RelPath,
    /// What happened to it.
    pub op: ChangeOp,
}

/// Who made a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    /// Agent name.
    pub agent: String,
    /// Model identifier, if known.
    pub model: Option<String>,
    /// Human on whose behalf the agent works, if any.
    pub human: Option<String>,
    /// The party answerable for the agent (P13): a person or an organisation, apart from `human`.
    /// Absent in records written before P13 and for agents nobody answers for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responsible: Option<Responsible>,
}

/// What kind of party answers for an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponsibleKind {
    /// A person.
    Person,
    /// An organisation.
    Org,
}

impl ResponsibleKind {
    /// `person` or `org`.
    pub fn name(self) -> &'static str {
        match self {
            ResponsibleKind::Person => "person",
            ResponsibleKind::Org => "org",
        }
    }

    /// Parses `person` or `org`.
    pub fn parse(text: &str) -> Option<ResponsibleKind> {
        match text {
            "person" => Some(ResponsibleKind::Person),
            "org" => Some(ResponsibleKind::Org),
            _ => None,
        }
    }
}

/// The party answerable for an agent (P13). `id` is opaque and stable: whoever assigns it (a platform
/// on top of jig) may rename or pseudonymise the party without touching a record, because jig never
/// interprets it. `verified` is whether the server took it from an authenticated token (`true`) or
/// the caller only declared it (`false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Responsible {
    /// Person or organisation.
    pub kind: ResponsibleKind,
    /// Opaque stable identifier.
    pub id: String,
    /// Informational name; never used to decide anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// Authenticated by the server (a token claim) rather than declared.
    #[serde(default)]
    pub verified: bool,
}

impl Responsible {
    /// The longest `id` jig accepts.
    pub const ID_MAX: usize = 128;

    /// Checks an `id`: 1 to 128 characters of letters, digits and `. _ - : @ / +`, nothing else, so it
    /// is safe in a trailer, a path and a log line.
    pub fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= Self::ID_MAX
            && id.chars().all(|c| {
                c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '@' | '/' | '+')
            })
    }
}

/// Identifier of a working folder, e.g. `example-03`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FolderId(pub String);

impl fmt::Display for FolderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Per-folder photo sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PhotoId(pub u64);

/// Why a transaction exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TxKind {
    /// The initial import of a directory.
    Import,
    /// The first record of a trunk other than the first (P1): its manifest is the one of the change
    /// it was born from (`Dossier::born_from`).
    Origin,
    /// A folder's change landed on the trunk.
    Land,
    /// A transaction that reverts an earlier one.
    Revert {
        /// The reverted transaction.
        of: TxId,
    },
}

/// One entry of the trunk log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxRecord {
    /// Sequence number (contiguous from 1).
    pub id: TxId,
    /// The previous trunk tip (`0` for the first record).
    pub parent: TxId,
    /// Hash of the manifest blob after this transaction.
    pub manifest: Hash,
    /// Changes relative to the parent manifest.
    pub changes: Vec<Change>,
    /// Kind of transaction.
    pub kind: TxKind,
    /// Why the change was made.
    pub motive: String,
    /// The task the author was working on.
    pub task: String,
    /// Who made it.
    pub author: Author,
    /// The working folder it came from, if any.
    pub folder: Option<FolderId>,
    /// Commit time, milliseconds since the Unix epoch.
    pub time_unix_ms: u64,
    /// The rich card of the change (contract F6); absent in records written before F6.
    #[serde(default, skip_serializing_if = "Dossier::is_empty")]
    pub dossier: Dossier,
    /// The server's own verifier made this reversion. Only its record construction sets it: no
    /// request, commit or card can. Whatever must know who reverted reads this, never `author`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_verifier: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(n: u8) -> Entry {
        Entry {
            mode: None,
            kind: EntryKind::File {
                executable: n.is_multiple_of(2),
            },
            hash: Hash([n; 32]),
            size: n as u64,
        }
    }

    #[test]
    fn tx_id_display_and_next() {
        assert_eq!(TxId(1234).to_string(), "@1234");
        assert_eq!(TxId(0).next(), TxId(1));
        assert_eq!(serde_json::to_string(&TxId(7)).unwrap(), "7");
    }

    #[test]
    fn dir_hash_is_the_hash_of_no_bytes_and_modes_are_exact_only_when_unusual() {
        assert_eq!(EntryKind::DIR_HASH, Hash::of(b""));
        let h = Hash([1; 32]);
        for (mode, exec, kept) in [
            (0o644, false, None),
            (0o755, true, None),
            (0o600, false, Some(0o600)),
            (0o750, true, Some(0o750)),
            (0o4755, true, Some(0o4755)),
            (0o664, false, Some(0o664)),
        ] {
            let e = Entry::file_with_mode(mode, h, 1);
            assert_eq!(
                (e.kind, e.mode),
                (EntryKind::File { executable: exec }, kept)
            );
            assert_eq!(e.file_mode(), Some(mode));
        }
        assert_eq!(Entry::empty_dir().file_mode(), None);
        // An ordinary entry serializes exactly as before this field existed.
        let json = serde_json::to_string(&Entry::file_with_mode(0o644, h, 1)).unwrap();
        assert!(!json.contains("mode"), "{json}");
        let odd = Entry::file_with_mode(0o600, h, 1);
        assert_eq!(
            serde_json::from_str::<Entry>(&serde_json::to_string(&odd).unwrap()).unwrap(),
            odd
        );
    }

    #[test]
    fn entry_json_shape() {
        let e = Entry {
            mode: None,
            kind: EntryKind::File { executable: true },
            hash: Hash([0; 32]),
            size: 3,
        };
        let v = serde_json::to_value(e).unwrap();
        assert_eq!(
            v["kind"],
            serde_json::json!({"type": "file", "executable": true})
        );
        let s = Entry {
            mode: None,
            kind: EntryKind::Symlink,
            hash: Hash([1; 32]),
            size: 1,
        };
        assert_eq!(
            serde_json::to_value(s).unwrap()["kind"],
            serde_json::json!({"type": "symlink"})
        );
    }

    #[test]
    fn record_round_trips() {
        let p = |s: &str| RelPath::new(s).unwrap();
        for kind in [TxKind::Import, TxKind::Land, TxKind::Revert { of: TxId(3) }] {
            let r = TxRecord {
                by_verifier: false,
                id: TxId(5),
                parent: TxId(4),
                manifest: Hash([9; 32]),
                changes: vec![
                    Change {
                        path: p("a"),
                        op: ChangeOp::Add(entry(1)),
                    },
                    Change {
                        path: p("b"),
                        op: ChangeOp::Modify {
                            from: entry(2),
                            to: entry(3),
                        },
                    },
                    Change {
                        path: p("c"),
                        op: ChangeOp::Delete(entry(4)),
                    },
                ],
                kind,
                motive: "why".into(),
                task: "t".into(),
                author: Author {
                    agent: "claude".into(),
                    model: Some("m".into()),
                    human: None,
                    responsible: None,
                },
                folder: Some(FolderId("example-03".into())),
                time_unix_ms: 1_700_000_000_000,
                dossier: Dossier::default(),
            };
            let s = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<TxRecord>(&s).unwrap(), r);
        }
    }

    /// A record exactly as the log held it before F6 (no `dossier`), and one with a field a future version adds.
    #[test]
    fn records_written_before_f6_still_read_and_do_not_grow_a_dossier() {
        let old = r#"{"id":7,"parent":6,"manifest":"0000000000000000000000000000000000000000000000000000000000000009","changes":[],"kind":{"type":"land"},"motive":"viejo","task":"t","author":{"agent":"a","model":null,"human":null},"folder":"p-01","time_unix_ms":5}"#;
        let r: TxRecord = serde_json::from_str(old).unwrap();
        assert_eq!(r.id, TxId(7));
        assert!(r.dossier.is_empty() && r.dossier.notes.is_none());
        let again = serde_json::to_string(&r).unwrap();
        assert!(
            !again.contains("dossier"),
            "an empty card is not written: {again}"
        );
        let newer = old.replace(r#""time_unix_ms":5"#, r#""time_unix_ms":5,"dossier":{"links":[{"kind":"follows","to":3}],"from_the_future":1}"#);
        let r: TxRecord = serde_json::from_str(&newer).unwrap();
        assert_eq!(r.dossier.links.len(), 1);
    }

    #[test]
    fn unknown_kind_is_rejected() {
        assert!(serde_json::from_str::<TxKind>(r#"{"type":"nope"}"#).is_err());
    }
}
