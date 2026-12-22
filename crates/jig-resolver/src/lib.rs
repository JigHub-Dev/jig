#![forbid(unsafe_code)]
//! The conflict resolver's side of jig (contract F3 §A): the conflict package a resolver receives,
//! the way its command is run, and the pure checks that decide whether what it left is acceptable.
//!
//! Nothing here knows about the server, a model or a project: the server (and the bench in
//! `resolvers/bench`) feed in bytes and paths and act on the verdicts that come back.

pub mod accept;
pub mod auth;
pub mod doc;
pub mod exec;
pub mod package;
pub mod repair;
#[cfg(target_os = "linux")]
pub mod sandbox_linux;
pub mod types;
pub mod unidiff;

pub use accept::{
    Verdict, VerdictFile, default_test_globs, expand_files, has_conflict_marks, read_verdict,
    read_verdict_at, shell_quote, test_paths,
};
pub use exec::{
    CREDENTIAL_PATHS, ExecOutcome, ExecSpec, LANDLOCK_ONLY_WARNING, Refusal, SandboxSpec,
    allow_landlock_only, credential_paths, is_resolver_process, peer_refusal, resolver_script_dirs,
    run_command, sandbox_available, sandbox_backend_name, sandbox_profile,
};
pub use package::{DiffItem, FileInput, PackageInput, SideInput, write_package};
pub use types::{
    AttemptReport, CONFLICT_DIR, ChangeInfo, CommandsInfo, ConflictPackage, FileInfo, HunkInfo,
    HunkSide, SCHEMA, SideInfo, VersionInfo,
};
