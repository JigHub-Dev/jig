//! Checking the trunk against what the agents were told.
//!
//! The audit opens the project store directly, so it only runs while no `jigd` is alive (the store's
//! log is locked by the server). It verifies the trunk on its own (contiguous ids, every record's
//! changes turn the previous manifest into its manifest, every blob exists) and against the
//! [`LandRecord`]s of the agents.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use jig_store::Store;
use jig_types::{ChangeOp, Entry, Manifest, RelPath, TxId, TxKind};

use crate::agent::{LandRecord, Outcome};

/// What an audit found out, beyond violations.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AuditStats {
    /// The trunk tip.
    pub tip: u64,
    /// Lands acknowledged with `@N` and found with the right content.
    pub acked_present: usize,
    /// Attempts without an answer whose record is in the trunk, complete.
    pub unacked_present: usize,
    /// Attempts without an answer that left nothing in the trunk.
    pub unacked_absent: usize,
    /// Lands rejected with an error, none of which is in the trunk.
    pub rejected_absent: usize,
}

/// A land attempt and the transaction that carries its motive, if any.
type Attempt<'a> = (&'a LandRecord, Option<u64>);

/// Verifies the trunk incrementally: records already verified are not read again.
#[derive(Debug)]
pub struct Auditor {
    verified: u64,
    previous: BTreeMap<RelPath, Entry>,
    motive_tx: HashMap<String, u64>,
    changed: HashMap<u64, BTreeSet<String>>,
    initial: BTreeSet<String>,
    reported: BTreeSet<String>,
}

impl Auditor {
    /// An auditor for a project whose `@1` holds exactly the paths `initial`.
    pub fn new(initial: BTreeSet<String>) -> Auditor {
        Auditor {
            verified: 0,
            previous: BTreeMap::new(),
            motive_tx: HashMap::new(),
            changed: HashMap::new(),
            initial,
            reported: BTreeSet::new(),
        }
    }

    /// The transaction that carries `motive`, among the records verified so far.
    pub fn tx_of(&self, motive: &str) -> Option<u64> {
        self.motive_tx.get(motive).copied()
    }

    /// Opens project `project` under `home` (the server must not be running), audits it against the
    /// journal and returns the findings.
    pub fn audit_home(
        &mut self,
        home: &Path,
        project: &str,
        journal: &[LandRecord],
    ) -> (AuditStats, Vec<String>, u64) {
        match Store::open(home, project) {
            Ok(store) => {
                let truncated = store.recovery().truncated_bytes;
                let (stats, problems) = self.audit(&store, journal);
                (stats, problems, truncated)
            }
            Err(e) => (
                AuditStats::default(),
                vec![format!("the trunk does not open: {e}")],
                0,
            ),
        }
    }

    /// Audits `store` against `journal`.
    pub fn audit(&mut self, store: &Store, journal: &[LandRecord]) -> (AuditStats, Vec<String>) {
        let mut problems = Vec::new();
        let tip = store.tip().0;
        if tip < self.verified {
            problems.push(format!(
                "the trunk shrank from @{} to @{tip}: acknowledged history was lost",
                self.verified
            ));
            return (AuditStats::default(), problems);
        }
        self.verify_records(store, tip, &mut problems);
        let stats = self.check_journal(store, journal, tip, &mut problems);
        // A problem that stays in the trunk is reported by the audit that finds it, not by every later one.
        problems.retain(|p| self.reported.insert(p.clone()));
        (stats, problems)
    }

    /// Checks the records after the last verified one: ids, parents, changes and blobs.
    fn verify_records(&mut self, store: &Store, tip: u64, problems: &mut Vec<String>) {
        for tx in self.verified + 1..=tip {
            let record = match store.record(TxId(tx)) {
                Ok(r) => r,
                Err(e) => {
                    problems.push(format!("@{tx} cannot be read: {e}"));
                    return;
                }
            };
            if record.id.0 != tx || record.parent.0 != tx - 1 {
                problems.push(format!(
                    "@{tx} has id {} and parent {}: ids are not contiguous",
                    record.id.0, record.parent.0
                ));
            }
            let expected_kind = if tx == 1 {
                TxKind::Import
            } else {
                TxKind::Land
            };
            if record.kind != expected_kind {
                problems.push(format!("@{tx} has kind {:?}", record.kind));
            }
            let mut next = self.previous.clone();
            let mut paths = BTreeSet::new();
            for change in &record.changes {
                paths.insert(change.path.as_str().to_string());
                let current = next.get(&change.path).copied();
                match &change.op {
                    ChangeOp::Add(e) => {
                        if current.is_some() {
                            problems.push(format!(
                                "@{tx}: {} is added but already exists",
                                change.path
                            ));
                        }
                        next.insert(change.path.clone(), *e);
                    }
                    ChangeOp::Modify { from, to } => {
                        if current != Some(*from) {
                            problems.push(format!(
                                "@{tx}: {} is modified from a stale entry",
                                change.path
                            ));
                        }
                        next.insert(change.path.clone(), *to);
                    }
                    ChangeOp::Delete(e) => {
                        if current != Some(*e) {
                            problems.push(format!(
                                "@{tx}: {} is deleted from a stale entry",
                                change.path
                            ));
                        }
                        next.remove(&change.path);
                    }
                }
            }
            match store.manifest(TxId(tx)) {
                Ok(manifest) => {
                    if manifest.entries != next {
                        problems.push(format!(
                            "@{tx}: its manifest is not the previous one plus its changes"
                        ));
                    }
                    self.check_blobs(store, tx, &manifest, &paths, problems);
                }
                Err(e) => problems.push(format!("@{tx}: its manifest cannot be read: {e}")),
            }
            if tx > 1 && self.motive_tx.insert(record.motive.clone(), tx).is_some() {
                problems.push(format!("@{tx}: the motive {} landed twice", record.motive));
            }
            self.changed.insert(tx, paths);
            self.previous = next;
            self.verified = tx;
        }
    }

    fn check_blobs(
        &self,
        store: &Store,
        tx: u64,
        manifest: &Manifest,
        changed: &BTreeSet<String>,
        problems: &mut Vec<String>,
    ) {
        for (path, entry) in &manifest.entries {
            let new_here = tx == 1 || changed.contains(path.as_str());
            if new_here && !store.contains(&entry.hash) {
                problems.push(format!(
                    "@{tx}: the content of {path} is missing from the store"
                ));
            }
        }
    }

    fn check_journal(
        &self,
        store: &Store,
        journal: &[LandRecord],
        tip: u64,
        problems: &mut Vec<String>,
    ) -> AuditStats {
        let mut stats = AuditStats {
            tip,
            ..AuditStats::default()
        };
        let known: BTreeSet<&str> = journal.iter().map(|r| r.motive.as_str()).collect();
        for (motive, tx) in &self.motive_tx {
            if !known.contains(motive.as_str()) {
                problems.push(format!(
                    "@{tx} ({motive}) is in the trunk but no agent sent it"
                ));
            }
        }
        let mut per_cycle: BTreeMap<(usize, usize), Vec<Attempt<'_>>> = BTreeMap::new();
        for r in journal {
            let tx = self.motive_tx.get(&r.motive).copied();
            per_cycle
                .entry((r.agent, r.cycle))
                .or_default()
                .push((r, tx));
            match (&r.outcome, tx) {
                (Outcome::Landed(n), Some(tx)) if *n == tx => {
                    self.check_content(store, r, tx, problems);
                    stats.acked_present += 1;
                }
                (Outcome::Landed(n), found) => problems.push(format!(
                    "{}: acknowledged as @{n} but the trunk has it at {found:?}",
                    r.motive
                )),
                (Outcome::Rejected, Some(tx)) => problems.push(format!(
                    "{}: rejected by the server but present as @{tx}",
                    r.motive
                )),
                (Outcome::Rejected, None) => stats.rejected_absent += 1,
                (Outcome::Pending | Outcome::Unknown, Some(tx)) => {
                    self.check_content(store, r, tx, problems);
                    stats.unacked_present += 1;
                }
                (Outcome::Pending | Outcome::Unknown, None) => stats.unacked_absent += 1,
                (Outcome::AlreadyIn, Some(tx)) => {
                    self.check_content(store, r, tx, problems);
                }
                (Outcome::AlreadyIn, None) => {}
            }
        }
        for ((agent, cycle), attempts) in per_cycle {
            let present: Vec<u64> = attempts.iter().filter_map(|(_, tx)| *tx).collect();
            if present.len() > 1 {
                problems.push(format!(
                    "agent {agent} cycle {cycle} landed more than once: {present:?}"
                ));
            }
            let already_in_needs_record = attempts
                .iter()
                .any(|(r, _)| r.outcome == Outcome::AlreadyIn && !r.expected.is_empty());
            if already_in_needs_record && present.is_empty() {
                problems.push(format!(
                    "agent {agent} cycle {cycle} was told its change was already in the trunk, but no record carries it"
                ));
            }
        }
        problems.extend(self.stray_paths(store, tip, journal));
        stats
    }

    /// The record `tx` must hold exactly the changes the attempt wrote, with exactly that content.
    fn check_content(&self, store: &Store, r: &LandRecord, tx: u64, problems: &mut Vec<String>) {
        let wanted: BTreeSet<String> = r.expected.keys().cloned().collect();
        if let Some(changed) = self.changed.get(&tx)
            && *changed != wanted
        {
            problems.push(format!(
                "@{tx} ({}) changed {changed:?} but the agent wrote {wanted:?}: a partial or foreign change",
                r.motive
            ));
        }
        let manifest = match store.manifest(TxId(tx)) {
            Ok(m) => m,
            Err(e) => {
                problems.push(format!("@{tx}: cannot read its manifest: {e}"));
                return;
            }
        };
        for (path, expected) in &r.expected {
            let found = RelPath::new(path)
                .ok()
                .and_then(|p| manifest.get(&p).map(|e| e.hash));
            if found != *expected {
                problems.push(format!(
                    "@{tx} ({}): {path} has content {found:?}, the agent wrote {expected:?}",
                    r.motive
                ));
            }
        }
    }

    /// Paths of the tip that neither the project nor any agent ever wrote.
    fn stray_paths(&self, store: &Store, tip: u64, journal: &[LandRecord]) -> Vec<String> {
        let Ok(manifest) = store.manifest(TxId(tip)) else {
            return Vec::new();
        };
        let written: BTreeSet<&str> = journal
            .iter()
            .flat_map(|r| r.expected.keys().map(String::as_str))
            .collect();
        manifest
            .entries
            .keys()
            .filter(|p| !self.initial.contains(p.as_str()) && !written.contains(p.as_str()))
            .map(|p| format!("{p} is in the trunk but nobody wrote it"))
            .collect()
    }
}
