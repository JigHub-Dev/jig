//! The JSON shapes of a conflict package and of the reports about attempts (contract F3 §A.3.1, §A.8).

use serde::{Deserialize, Serialize};

/// Version of the `conflict.json` schema.
pub const SCHEMA: u32 = 1;
/// Where the package keeps everything that is not the project tree, relative to its root.
pub const CONFLICT_DIR: &str = ".jig/conflict";

/// One change of a side: a trunk transaction, or the folder's own not-yet-landed change (`tx: null`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeInfo {
    /// The `@N` of the change, `None` while it has not entered.
    pub tx: Option<u64>,
    /// Who made it.
    pub agent: String,
    /// The task it belongs to.
    pub task: String,
    /// Why it was made.
    pub motive: String,
    /// The long notes the author wrote for the change (untrusted text; clipped), when there are any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Its links to other changes, as `kind @N`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
}

/// One side of the conflict: the folder that wants to land (`mine`) or the trunk (`theirs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideInfo {
    /// The working folder, for the folder's side.
    pub folder: Option<String>,
    /// The agent of the side (for the trunk, of its latest change).
    pub agent: String,
    /// The task (`jig start "…"`).
    pub task: String,
    /// The motive of the `land` (for the trunk, of its latest change).
    pub motive: String,
    /// The changes the side is made of, newest first for the trunk.
    pub changes: Vec<ChangeInfo>,
    /// Test files the side added or modified.
    pub tests: Vec<String>,
    /// Package path of the side's complete diff.
    pub diff: String,
}

/// One version of a conflicted file kept in the package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    /// Package path of the exact content.
    pub file: String,
    /// Size in bytes.
    pub size: u64,
    /// BLAKE3 of the content, hex.
    pub hash: String,
}

/// A side of a clashing stretch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkSide {
    /// First line (1-based).
    pub start: usize,
    /// Number of lines.
    pub count: usize,
    /// The lines, capped.
    pub lines: Vec<String>,
}

/// A clashing stretch of lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HunkInfo {
    /// The stretch in the base.
    pub base: HunkSide,
    /// The folder's lines.
    pub mine: HunkSide,
    /// The trunk's lines.
    pub theirs: HunkSide,
}

/// One conflicted path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    /// Position in the list.
    pub index: usize,
    /// The path in the project.
    pub path: String,
    /// `modify_modify`, `add_add`, `modify_delete` or `delete_modify`.
    pub kind: String,
    /// The merge rule that ran.
    pub rule: String,
    /// Whether the file in the tree carries conflict marks (a text file both sides have).
    pub text: bool,
    /// The common ancestor, if the file existed.
    pub base: Option<VersionInfo>,
    /// The folder's version.
    pub mine: Option<VersionInfo>,
    /// The trunk's version.
    pub theirs: Option<VersionInfo>,
    /// The clashing stretches (text files).
    pub hunks: Vec<HunkInfo>,
    /// Clashing JSON keys (rule `keys`).
    pub keys: Vec<String>,
    /// A remark from the merge.
    pub note: Option<String>,
}

/// The project's commands the resolver's result must pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandsInfo {
    /// `[commands] check`.
    pub check: Option<String>,
    /// `[commands] test`.
    pub test: Option<String>,
    /// `[resolver] side_test`.
    pub side_test: Option<String>,
}

/// What one attempt of the resolver came to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptReport {
    /// 1-based attempt number.
    pub attempt: u32,
    /// `accepted` or `rejected`.
    pub outcome: String,
    /// Why it was rejected (`markers`, `tests_failed`, …); empty when accepted.
    pub reason: String,
    /// Detail: the tail of a failing command's output, the offending paths.
    pub detail: String,
    /// The verdict the resolver gave, if it gave one.
    pub verdict: Option<String>,
    /// The resolver's own explanation.
    pub explanation: String,
    /// Wall-clock milliseconds of the attempt.
    pub duration_ms: u64,
    /// Paths the resolver changed that were not conflicted (ignored).
    pub ignored_paths: Vec<String>,
    /// `on`, `off` or `unavailable`: whether writes were confined to the package.
    pub sandbox: String,
    /// The side whose tests failed, when that was the reason.
    pub side: Option<String>,
    /// What the command left behind: exit code, time, cost, the tail of its output (contract F12 §5).
    #[serde(default)]
    pub diag: Option<crate::auth::RunDiag>,
}

/// `conflict.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConflictPackage {
    /// [`SCHEMA`].
    pub schema: u32,
    /// Project name.
    pub project: String,
    /// Unique id of this package.
    pub package_id: String,
    /// 1-based attempt.
    pub attempt: u32,
    /// Attempts allowed.
    pub max_attempts: u32,
    /// The trunk version the folder's change started from.
    pub base_tx: u64,
    /// The trunk version the change must be joined with.
    pub tip_tx: u64,
    /// The folder that wants to land.
    pub mine: SideInfo,
    /// The trunk.
    pub theirs: SideInfo,
    /// The conflicted paths.
    pub files: Vec<FileInfo>,
    /// The commands the result must pass.
    pub commands: CommandsInfo,
    /// What earlier attempts did.
    pub previous_attempts: Vec<AttemptReport>,
    /// Package path where the resolver writes its verdict.
    pub verdict_file: String,
}
