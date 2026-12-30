#![forbid(unsafe_code)]
//! Shared types, validation and errors for jig.

mod dossier;
mod error;
mod hash;
pub mod lang;
pub mod limits;
mod manifest;
mod model;
mod name;
mod path;
pub mod refusal;
mod secrets;
pub mod stored;
pub mod trunk;

pub use dossier::{
    AgentOrigin, AgentTest, BornFrom, Claimed, Dossier, Evidence, GitOrigin, Graft, Link, LinkKind,
    NotesRedacted, RanCommand,
};
pub use error::{ErrorCode, JigError};
pub use hash::Hash;
pub use manifest::{
    MAX_NAME_BYTES, MAX_PATH_BYTES, MAX_PATH_DEPTH, Manifest, NameIndex, Spellings,
    check_case_collisions, check_path_bounds, merged_on_disk, same_key_pairs, spelling_collision,
};
pub use model::{
    Author, Change, ChangeOp, Entry, EntryKind, FolderId, PhotoId, Responsible, ResponsibleKind,
    TxId, TxKind, TxRecord,
};
pub use name::{name_key, zone_key};
pub use path::{
    RelPath, is_git_dir_name, is_jig_dir_name, is_rename_temp_name, slashed, windows_name_problem,
};
pub use secrets::secret_like;

/// How many days a server remembers what a `land` answered: a copy without a connection may send
/// that very request again that long after. An older one is not sent without asking a person.
pub const LAND_ANSWERS_KEPT_DAYS: u64 = 90;

/// The `--idle-exit` of the `jigd` of a copy of a server, whoever starts it.
pub const CLONE_IDLE_EXIT_S: &str = "900";

/// Whether a `land` saved this long ago may no longer be remembered by its server (a day early).
pub fn land_answer_forgotten(waited: std::time::Duration) -> bool {
    waited.as_secs() >= (LAND_ANSWERS_KEPT_DAYS - 1) * 24 * 3600
}

/// Result alias used across jig crates.
pub type Result<T, E = JigError> = std::result::Result<T, E>;
