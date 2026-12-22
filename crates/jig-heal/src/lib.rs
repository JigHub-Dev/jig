#![forbid(unsafe_code)]
//! Pure logic of curing the trunk (contract F4 §3): which change broke the tests, what to do about it,
//! and how to undo or redo a change by a three-way merge.
//!
//! Nothing here touches the file system, a clock or a process: the server implements [`World`] with
//! real test runs and acts on the [`Outcome`] that comes back.

mod auto;
mod failure;
mod hints;
mod plan;
mod rerun;
mod search;
mod suspects;

pub use auto::{auto_rerun, detect, nothing_to_run};
pub use failure::{
    FailedTest, Failure, Format, Location, MAX_TESTS, TestId, clean_name, parse_failure,
    static_error_files,
};
pub use hints::{
    derive_keys, failing_tests, hint_scores, is_failure_line, pick_hint, strong_suspects, summarize,
};
pub use plan::{Redo, Undo, redo_change, undo_change};
pub use rerun::{expand_rerun, restrict, safe_name, unquoted_list_placeholder};
pub use search::{Decision, Outcome, Probe, Reason, Without, World, investigate, investigate_with};
pub use suspects::{Layout, files_touching, last_touching, layout, resolve_file, split_groups};
