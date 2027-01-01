#![forbid(unsafe_code)]
//! Ignore rules, folder photos with a stat cache, applying manifests to folders and template cloning.
//!
//! [`scan`] turns a folder into a [`jig_types::Manifest`] and stores the new contents; [`apply`] writes
//! only the difference between two manifests into a folder without destroying anything unexpected;
//! [`clone_tree`] creates a folder from a template with copy-on-write directory clones.

mod apply;
mod cache;
mod generated;
mod respell;
mod rules;
mod scan;
mod tree;
mod warm;

#[cfg(test)]
mod tests;

pub use apply::{
    ApplyOptions, ApplyOutcome, apply, apply_with, check_writable, ignored_among,
    ignored_by_rule_files, is_occupied_dir,
};
pub use cache::StatCache;
pub use respell::{Discard, Respelling, finish_renames, respell};
pub use rules::{
    MAX_LINK, MAX_RULE_BYTES, MAX_TREE_RULE_BYTES, MAX_TREE_RULE_PATTERNS, RULE_FILES, TreeRules,
    blocked_message, is_blocked_name, is_blocked_path, is_builtin_ignored_name, link_stays_inside,
};
pub use scan::{ScanOutcome, ScanStats, add_versioned, scan};
pub use tree::clone_tree;
pub use warm::bump_epoch;
