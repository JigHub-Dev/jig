//! Where a project was copied from (`origin.json`, P6) and which projects hold the same contents.
//!
//! `origin.json` is written once, inside the staging directory of a copy, so it exists from the moment
//! the project does and is never edited afterwards. It is not a transaction of the trunk.
//!
//! `shares_store_with` is the one fact the later requests build on: P10 (tombstones) walks it to
//! retire a content in every project that may hold it. A copy, whatever the sharing mode, leaves the
//! same contents in two projects, so the relation is "connected by copies", not "shares inodes":
//!
//! ```text
//! A --copy--> B --copy--> C        shares_store_with(A) = [B, C]
//!  \--copy--> D                    shares_store_with(D) = [A, B, C]
//! ```
//!
//! Hook for P10: for every name this returns, retire the blob there too (with `link` the inode is
//! shared, so unlinking in one project leaves the others as they were: each one must be unlinked on
//! its own). Nothing in the store deletes across projects today.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use jig_types::JigError;
use serde::{Deserialize, Serialize};

use crate::{list_projects, project_dir};

type Result<T> = std::result::Result<T, JigError>;

/// File name inside the project directory.
pub const ORIGIN_FILE: &str = "origin.json";
/// Version of the file layout.
pub const ORIGIN_FORMAT: u32 = 1;
/// The trunk every project has until P1 adds more.
pub const DEFAULT_TRUNK: &str = "principal";

/// How the blocks of the copied contents are held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    /// Reflink (`clonefile`, `FICLONE`): separate files that share blocks. Falls back to a plain copy
    /// per file where the volume cannot clone.
    Clone,
    /// Hard link of each immutable blob and pack: the same file in both projects.
    Link,
    /// A byte copy of everything.
    None,
}

impl ShareMode {
    /// The name used in arguments and in `origin.json`.
    pub fn name(self) -> &'static str {
        match self {
            ShareMode::Clone => "clone",
            ShareMode::Link => "link",
            ShareMode::None => "none",
        }
    }

    /// Reads a name given by a client.
    pub fn parse(name: &str) -> Result<ShareMode> {
        match name {
            "clone" => Ok(ShareMode::Clone),
            "link" => Ok(ShareMode::Link),
            "none" => Ok(ShareMode::None),
            other => Err(JigError::invalid(format!(
                "--share-store={other} no existe: usa clone, link o none"
            ))),
        }
    }
}

/// How `derived@N` corresponds to `source@N`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxMap {
    /// Every `@N` up to and including this one is the same change in both projects, with the same
    /// record and the same manifest. Past it the derived project has its own changes.
    pub identity_through: u64,
}

/// The contents of `origin.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginInfo {
    /// [`ORIGIN_FORMAT`].
    pub format: u32,
    /// The project it was copied from.
    pub project: String,
    /// The trunk of that project.
    pub trunk: String,
    /// The last `@N` copied.
    pub cut_tx: u64,
    /// Hash of the manifest at the cut.
    pub cut_manifest: String,
    /// When it was copied, milliseconds since the Unix epoch.
    pub copied_ms: u64,
    /// Who asked for the copy.
    pub copied_by: String,
    /// What the client asked for: how the blocks are held.
    pub share_store: ShareMode,
    /// Whether the long notes were copied.
    pub notes_copied: bool,
    /// The correspondence of `@N` between the two projects.
    pub map: TxMap,
    /// `project` and every project it descends from, nearest first: what is known of the line stays
    /// here when one of them is deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ancestors: Vec<String>,
}

/// Writes `origin.json` into `dir` (the staging directory of a copy).
pub fn write_origin(dir: &Path, info: &OriginInfo) -> Result<()> {
    jig_fs::write_atomic(
        &dir.join(ORIGIN_FILE),
        &serde_json::to_vec_pretty(info)?,
        jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        },
    )?;
    Ok(())
}

/// Reads `origin.json` of the project stored in `dir`; `None` for a project that is not a copy.
pub fn read_origin(dir: &Path) -> Result<Option<OriginInfo>> {
    match std::fs::read(dir.join(ORIGIN_FILE)) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| JigError::corrupt(format!("{ORIGIN_FILE}: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Every project `name` descends from by copies, nearest first, also past one that no longer exists.
pub fn ancestry(home: &Path, name: &str) -> Result<Vec<String>> {
    let mut found: Vec<String> = Vec::new();
    let mut current = name.to_string();
    let mut next = 0;
    loop {
        if let Some(origin) = read_origin(&project_dir(home, &current))? {
            for parent in std::iter::once(origin.project).chain(origin.ancestors) {
                if parent != name && !found.contains(&parent) {
                    found.push(parent);
                }
            }
        }
        let Some(parent) = found.get(next) else {
            return Ok(found);
        };
        current = parent.clone();
        next += 1;
    }
}

/// The projects that were copied directly from `name`, with the origin each recorded.
pub fn derivatives(home: &Path, name: &str) -> Result<Vec<(String, OriginInfo)>> {
    let mut out = Vec::new();
    for other in list_projects(home)? {
        if let Some(origin) = read_origin(&project_dir(home, &other))?
            && origin.project == name
        {
            out.push((other, origin));
        }
    }
    Ok(out)
}

/// Every other project that holds, or may hold, contents of `name`: the ones it was copied from, the
/// ones copied from it, and the ones that share an ancestor with it, however far. Sorted, without
/// `name`, and only projects that exist.
pub fn shares_store_with(home: &Path, name: &str) -> Result<Vec<String>> {
    let existing: BTreeSet<String> = list_projects(home)?.into_iter().collect();
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for project in &existing {
        if let Some(origin) = read_origin(&project_dir(home, project))?
            && existing.contains(&origin.project)
        {
            edges
                .entry(project.clone())
                .or_default()
                .insert(origin.project.clone());
            edges
                .entry(origin.project)
                .or_default()
                .insert(project.clone());
        }
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut stack = vec![name.to_string()];
    while let Some(next) = stack.pop() {
        if let Some(neighbours) = edges.get(&next) {
            for n in neighbours {
                if seen.insert(n.clone()) {
                    stack.push(n.clone());
                }
            }
        }
    }
    seen.remove(name);
    Ok(seen.into_iter().collect())
}
