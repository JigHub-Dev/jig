//! What the server tells a merge about the trunk's past, so that it follows renamed files, and the
//! text of a conflict about names.

// lang:file

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use jig_core::{Clash, History, RenameClash, Step};
use jig_store::Store;
use jig_types::{ChangeOp, Entry, RelPath, TxRecord, tr};

/// How many of the latest records are searched for the one that removed a path.
const RECENT_RECORDS: u64 = 2000;
/// How many records are read at a time, newest first.
const CHUNK: u64 = 32;

#[derive(Default)]
struct Read {
    /// Newest first.
    steps: Vec<Step>,
    /// Whether the server of a copy follows renames too; unknown until first needed.
    usable: Option<bool>,
}

/// Asks the server of a copy whether it follows renames too.
pub(crate) type CopyFollows = Box<dyn Fn() -> bool + Send + Sync>;

/// The trunk log of one project as a merge reads it.
pub(crate) struct TrunkHistory<'a> {
    store: &'a Store,
    /// Where the project's folders are made, whose disk says whether two spellings are one file.
    folders: PathBuf,
    /// For a copy of a project of another server: asks that server whether it follows renames.
    copy_of: Option<CopyFollows>,
    read: Mutex<Read>,
}

impl<'a> TrunkHistory<'a> {
    pub(crate) fn new(store: &'a Store, folders: PathBuf, copy_of: Option<CopyFollows>) -> Self {
        TrunkHistory {
            store,
            folders,
            copy_of,
            read: Mutex::default(),
        }
    }
}

fn step(record: TxRecord) -> Step {
    let mut changes = record.changes;
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Step {
        tx: Some(record.id.0),
        changes: Arc::new(changes),
    }
}

impl History for TrunkHistory<'_> {
    fn follows(&self) -> bool {
        let mut read = crate::util::lock(&self.read);
        *read.usable.get_or_insert_with(|| match &self.copy_of {
            Some(asks) => asks(),
            None => true,
        })
    }

    fn spellings_are_apart(&self) -> bool {
        // With no folder on this disk (a server that only holds the trunk) they are two names.
        !jig_fs::folds_names(&self.folders).unwrap_or(false)
    }

    fn since_removal(&self, path: &RelPath) -> Vec<Step> {
        let mut read = crate::util::lock(&self.read);
        let tip = self.store.tip().0;
        let floor = tip.saturating_sub(RECENT_RECORDS);
        let removes = |step: &Step| {
            step.changes
                .binary_search_by(|c| c.path.cmp(path))
                .is_ok_and(|i| matches!(step.changes[i].op, ChangeOp::Delete(_)))
        };
        let mut looked = 0;
        loop {
            if let Some(at) = read.steps[looked..].iter().position(removes) {
                let mut found = read.steps[..=looked + at].to_vec();
                found.reverse();
                return found;
            }
            looked = read.steps.len();
            let last = tip.saturating_sub(looked as u64);
            if last <= floor {
                return Vec::new();
            }
            let first = (last.saturating_sub(CHUNK) + 1).max(floor + 1);
            match self.store.records(first..=last) {
                Ok(records) if !records.is_empty() => {
                    read.steps.extend(records.into_iter().rev().map(step));
                }
                _ => return Vec::new(),
            }
        }
    }

    fn alike(&self, a: &Entry, b: &Entry) -> bool {
        crate::diffs::alike(self.store, a, b)
    }
}

/// Two lines: what happened to the names, and the `resolve` that settles it. `who` is the change of
/// the trunk that did it, as `@12 (agente X)`.
pub(crate) fn note(path: &RelPath, clash: &RenameClash, who: &str) -> String {
    let path = path.as_str();
    match &clash.clash {
        Clash::BothRenamed { old, theirs } => {
            let (a, c) = (old.as_str(), theirs.as_str());
            tr!(
                es: "{a}: tú lo renombraste a {path} y {who} a {c}.\njig resolve {path} --theirs se queda con {c}; --mine se queda con {path}",
                en: "{a}: you renamed it to {path} and {who} to {c}.\njig resolve {path} --theirs keeps {c}; --mine keeps {path}"
            )
        }
        Clash::IDeleted { theirs } => {
            let c = theirs.as_str();
            tr!(
                es: "{path}: tú lo borraste y {who} lo renombró a {c}.\njig resolve {path} --theirs lo conserva como {c}; --mine lo borra",
                en: "{path}: you deleted it and {who} renamed it to {c}.\njig resolve {path} --theirs keeps it as {c}; --mine deletes it"
            )
        }
        Clash::TheyDeleted { old } => {
            let a = old.as_str();
            tr!(
                es: "{a}: tú lo renombraste a {path} y {who} lo borró.\njig resolve {path} --theirs lo borra; --mine conserva {path}",
                en: "{a}: you renamed it to {path} and {who} deleted it.\njig resolve {path} --theirs deletes it; --mine keeps {path}"
            )
        }
        Clash::FolderMoved { from, to, .. } => {
            let moved = format!("{to}{}", path.strip_prefix(from.as_str()).unwrap_or(path));
            tr!(
                es: "{path}: {who} movió la carpeta {from}/ a {to}/.\njig resolve {path} --theirs lleva tu archivo a {moved}; --mine lo deja en {path}",
                en: "{path}: {who} moved the folder {from}/ to {to}/.\njig resolve {path} --theirs moves your file to {moved}; --mine leaves it at {path}"
            )
        }
        Clash::SameName => tr!(
            es: "{path}: tú y {who} pusisteis ahí archivos distintos.\njig resolve {path} --theirs se queda con el del tronco; --mine se queda con el tuyo",
            en: "{path}: you and {who} put different files there.\njig resolve {path} --theirs keeps the trunk’s; --mine keeps yours"
        ),
    }
}
