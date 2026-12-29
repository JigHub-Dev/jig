#![forbid(unsafe_code)]
//! The Git side of jig, shared by the server and the client: the deterministic mirror of a trunk, the
//! reading of a Git repository and the trailers of a commit message. It only needs the `git` binary.

mod confine;
mod format;
mod message;
mod mirror;
mod repo;
mod stop;

pub use confine::{Confinement, confined, limits_config};
pub use format::{ObjectFormat, in_repo, init_args, object_format, remote_format};
pub use message::{Parsed, parse_message};
pub use mirror::{
    CommitHead, MirrorOpts, commit_head, commit_message, export, export_to, git, git_err,
    on_command, run_git,
};
pub use repo::{
    CatFile, CatSizes, Header, IDENT_EMAIL_MAX, IDENT_NAME_MAX, LOG_FORMAT, MAX_TOKEN_BYTES, Raw,
    parse_header, parse_raw, read_raws, stream_commits,
};
pub use stop::{check_stop, stoppable};
