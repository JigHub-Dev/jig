//! The rich card of a change (contract F6 §2): notes, typed links and what the server observed.
//!
//! Everything here is optional in the trunk log: a record written before F6 has no `dossier` and reads
//! as an empty one.

use serde::{Deserialize, Serialize};

use crate::hash::Hash;
use crate::model::TxId;

/// How a change relates to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// Declared: this change continues the work of the target.
    Follows,
    /// Declared: this change fixes the target.
    Fixes,
    /// Declared: related without order.
    Relates,
    /// Server: reapplies a change that was reverted.
    Reapplies,
    /// Server: this change is the repairer's fix for a reversion (F11); `to` is the reverting change.
    Repairs,
    /// Server: it resolved a conflict with the target.
    ResolvesConflictWith,
    /// Server: entered in the same batch as the target.
    BatchWith,
}

impl LinkKind {
    /// The kinds an agent may declare.
    pub const DECLARED: [LinkKind; 3] = [LinkKind::Follows, LinkKind::Fixes, LinkKind::Relates];

    /// The name used in flags, JSON and text (`resolves_conflict_with` has a dash on the command line).
    pub fn name(self) -> &'static str {
        match self {
            LinkKind::Follows => "follows",
            LinkKind::Fixes => "fixes",
            LinkKind::Relates => "relates",
            LinkKind::Reapplies => "reapplies",
            LinkKind::Repairs => "repairs",
            LinkKind::ResolvesConflictWith => "resolves_conflict_with",
            LinkKind::BatchWith => "batch_with",
        }
    }

    /// Parses a declared kind.
    pub fn declared(name: &str) -> Option<LinkKind> {
        LinkKind::DECLARED
            .into_iter()
            .find(|k| k.name() == name.replace('-', "_"))
    }
}

/// A typed edge from the change that holds it to `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Link {
    /// The relation.
    pub kind: LinkKind,
    /// The other change.
    pub to: TxId,
}

/// A command the server ran for the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RanCommand {
    /// The command line (a zone's name for a zone command).
    pub command: String,
    /// Wall time.
    pub duration_ms: u64,
}

/// The `jig test` receipt of the photo that entered. The client ran it: it is reported, not verified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTest {
    /// The command line.
    pub command: String,
    /// Its exit code.
    pub exit_code: i64,
    /// Wall time.
    pub duration_ms: u64,
    /// The receipt file name.
    pub receipt: String,
}

/// What the server itself observed when the change entered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// The `check` the server ran on the batch that held the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<RanCommand>,
    /// Zone commands the server ran (each passed, or the change would not be here).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub zones: Vec<RanCommand>,
    /// The receipt of the agent's own `jig test`, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_test: Option<AgentTest>,
    /// Who approved it, when a person did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    /// Who entered the change when it was written by someone else (P3 §3.1, `land --author`): the
    /// identity the server verified for the caller (the `sub` of a token, or `local:<user>` on the
    /// socket). The author the caller declared is `Author::human`; this field is what the server saw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_by: Option<String>,
    /// How many changes entered together.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub batch_size: u32,
    /// The batch they entered in (`queue.recent[].batch_id`): the milliseconds when it started, unique per project.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub batch_id: u64,
    /// What the server noticed about the change and told the agent (`task_mismatch`, `mixed_areas`…).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Evidence {
    /// Whether nothing was observed.
    pub fn is_empty(&self) -> bool {
        *self == Evidence::default()
    }
}

/// The optional part of a record added by F6.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dossier {
    /// Blob holding the long notes (markdown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<Hash>,
    /// Size of the notes blob.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub notes_bytes: u64,
    /// The notes exist but this project does not hold them (a copy made with `--no-notes`): why, and
    /// the hash and size they have where they were written. `notes` is then `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_redacted: Option<NotesRedacted>,
    /// Typed links to other changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// What the server observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
    /// The Git commit this change came from (`jig git import --history`, a `git push`): the Git
    /// mirror writes it back verbatim, so the commit keeps its SHA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitOrigin>,
    /// The commit whose tree `@1` of an import without history holds: there is no commit to write
    /// back, only the SHA to look it up by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_of: Option<String>,
    /// Where in the tree of agents the change came from (P14): session, sub-agent path and parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<AgentOrigin>,
    /// On the first record of a trunk (`TxKind::Origin`, P1): the change of another trunk it was born
    /// from. Its manifest is that change's manifest; no content is copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub born_from: Option<BornFrom>,
    /// On a change entered by `jig graft` (P1): the change or range of another trunk it carries over.
    /// A graft is metadata, never a second parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graft: Option<Graft>,
    /// The change a held `revert` undoes, kept while it waits for approval. An entered record says
    /// it with `TxKind::Revert` and leaves this empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverts: Option<TxId>,
    /// On a change that came from another jig server (`jig push`): what that server says of it,
    /// not checked here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_origin: Option<serde_json::Value>,
    /// On such a change, the fields that server did not publish.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted: Vec<String>,
    /// Fields cut to their limit because the commit the change came from had them longer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<crate::limits::Truncated>,
}

/// The change of another trunk a trunk was born from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BornFrom {
    /// The trunk it was born from.
    pub trunk: String,
    /// The change of that trunk whose tree is the first tree of the new one.
    pub tx: u64,
}

/// What a graft carried over (P1 §5.4): records `from..=to` of `trunk`, one by one or squashed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Graft {
    /// The trunk the change came from.
    pub trunk: String,
    /// First change carried over.
    pub from: u64,
    /// Last change carried over (equal to `from` for one change).
    pub to: u64,
    /// Whether a range was entered as one change (`--squash`).
    #[serde(default)]
    pub squash: bool,
    /// Whether the result is exactly the change of the origin: no conflict was resolved by hand and
    /// nothing from the destination was merged into it.
    #[serde(default)]
    pub exact: bool,
}

/// Notes a project does not hold. P10 (tombstones) reuses it with another `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesRedacted {
    /// `not_copied` for a copy made without notes.
    pub reason: String,
    /// Hash of the notes where they were written.
    pub hash: Hash,
    /// Their size in bytes.
    pub bytes: u64,
}

/// The place of a change in the tree of agents (P14). All of it is what the caller declares; `session` is an
/// opaque short hash, never the client's raw session id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOrigin {
    /// `session/subagent/…`, the identity the change was entered with.
    pub agent_path: String,
    /// Opaque short hash of the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The agent path of whoever launched this agent, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// What this agent was asked to do inside the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtask: Option<String>,
    /// The folder this one was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_folder: Option<String>,
}

/// What a commit says about who made it: what Git declares, never checked. Nothing decides
/// anything by it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claimed {
    /// The Git author, `Name <email>`.
    pub author: String,
    /// The `Jig-Agent`, `Jig-Model` and `Jig-Human` trailers of the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human: Option<String>,
}

/// The identity of the Git commit a change was made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOrigin {
    /// The commit's SHA in the repository it came from.
    pub commit: String,
    /// The author as Git writes it: `Name <email> <seconds> <+hhmm>`.
    pub author: String,
    /// The committer, in the same form.
    pub committer: String,
    /// The message exactly as Git stores it.
    pub message: String,
    /// When the commit is a merge brought in by an import: the SHAs of the commits it merged, which
    /// have no `@N` of their own (oldest first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged: Vec<String>,
    /// Of an upload, whose author is who uploaded: who Git says it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed: Option<Claimed>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

impl Dossier {
    /// Whether the record carries nothing of F6.
    pub fn is_empty(&self) -> bool {
        self.notes.is_none()
            && self.notes_redacted.is_none()
            && self.links.is_empty()
            && self.evidence.as_ref().is_none_or(Evidence::is_empty)
            && self.git.is_none()
            && self.snapshot_of.is_none()
            && self.origin.is_none()
            && self.born_from.is_none()
            && self.graft.is_none()
            && self.reverts.is_none()
            && self.declared_origin.is_none()
            && self.omitted.is_empty()
            && self.truncated.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_push_declares_is_not_empty() {
        let declared = Dossier {
            declared_origin: Some(serde_json::json!({"green": "full"})),
            ..Dossier::default()
        };
        let omitted = Dossier {
            omitted: vec!["reason".into()],
            ..Dossier::default()
        };
        assert!(!declared.is_empty() && !omitted.is_empty());
    }

    #[test]
    fn declared_kinds_accept_dashes_and_nothing_else() {
        assert_eq!(LinkKind::declared("follows"), Some(LinkKind::Follows));
        assert_eq!(LinkKind::declared("fixes"), Some(LinkKind::Fixes));
        assert_eq!(LinkKind::declared("batch-with"), None);
        assert_eq!(LinkKind::declared("reapplies"), None);
        assert_eq!(LinkKind::declared("repairs"), None);
    }

    #[test]
    fn a_git_origin_makes_the_card_non_empty_and_round_trips() {
        let d = Dossier {
            git: Some(GitOrigin {
                merged: Vec::new(),
                commit: "a".repeat(40),
                author: "Ana <a@b> 1 +0000".into(),
                committer: "Ana <a@b> 1 +0000".into(),
                message: "hola\n".into(),
                claimed: None,
            }),
            ..Dossier::default()
        };
        assert!(!d.is_empty());
        let s = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Dossier>(&s).unwrap(), d);
    }

    #[test]
    fn an_agent_origin_round_trips_and_leaves_old_records_unchanged() {
        let d = Dossier {
            origin: Some(AgentOrigin {
                agent_path: "claude-3f9a2c/general-purpose-b81e".into(),
                session: Some("3f9a2c".into()),
                ..AgentOrigin::default()
            }),
            ..Dossier::default()
        };
        assert!(!d.is_empty());
        let s = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Dossier>(&s).unwrap(), d);
        assert!(
            !serde_json::to_string(&Dossier::default())
                .unwrap()
                .contains("origin")
        );
    }

    #[test]
    fn empty_dossier_is_not_written_and_old_records_read() {
        assert!(Dossier::default().is_empty());
        let d = Dossier {
            links: vec![Link {
                kind: LinkKind::Follows,
                to: TxId(7),
            }],
            ..Dossier::default()
        };
        let s = serde_json::to_string(&d).unwrap();
        assert_eq!(s, r#"{"links":[{"kind":"follows","to":7}]}"#);
        assert_eq!(serde_json::from_str::<Dossier>(&s).unwrap(), d);
        assert_eq!(
            serde_json::from_str::<Dossier>("{}").unwrap(),
            Dossier::default()
        );
    }
}
