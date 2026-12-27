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

/// Result alias used across jig crates.
pub type Result<T, E = JigError> = std::result::Result<T, E>;
