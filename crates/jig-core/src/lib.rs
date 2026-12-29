#![forbid(unsafe_code)]
//! Pure logic over manifests: diff, per-file three-way merge, drafts, land and sync plans.
//!
//! Nothing here touches the file system, a clock or the network; the server feeds in manifests
//! and acts on the plans that come back.

mod batch;
pub mod blame;
mod diff;
mod draftnames;
mod find;
mod follow;
mod glob;
mod gonames;
mod jsonkeys;
mod lines;
mod merge;
mod order;
mod personal;
mod plan;
mod removal;
pub mod review;
#[cfg(test)]
mod review_tests;
mod rsnames;
mod rules;
mod secrets;
mod sequence;
mod setlines;

pub use batch::{
    BatchInput, BatchOps, BatchPlan, PlannedMember, Rejection, Settled, plan_batch, settle,
};
pub use diff::{diff, draft, touches};
pub use draftnames::{Added, ReadBlob, added_by_both, added_names, declared_twice, declares_names};
pub use follow::{Clash, History, Moved, RenameClash, Step, resolve_rename};
pub use glob::Glob;
pub use gonames::{NameCache, Repeated, repeated_go_names};
pub use jsonkeys::{KeysMerge, merge_keys};
pub use lines::{
    ConflictHunk, LineHunk, Merge3, Span, line_hunks, merge3_lines, merge3_lines_marked,
    merge3_lines_union, merge3_lines_union_marked, split_lines,
};
pub use merge::{
    ConflictInfo, ConflictKind, ContentMerge, ContentMerger, FileConflict, MergeNote, MergeResult,
    NoContentMerge, RegenRequest, merge_files,
};
pub use order::merge_order;
pub use plan::{
    Conflicts, FolderAction, LandPlan, Resolution, SyncPlan, Take, land_plan, resolve, respell,
    sync_plan,
};
pub use removal::{Inversion, Kept, Lines, Outcome, invert, is_migration, undo_file};
pub use rules::{
    Blobs, DEFAULT_MAX_BYTES, Rule, RuleMerger, RuleSet, RuleSpec, STRUCTURED_MAX_BYTES,
    looks_generated,
};
pub use sequence::{OnDuplicate, Renumbered, SequenceOutcome, SequenceRule};
pub use setlines::merge_set_lines;
