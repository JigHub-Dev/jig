//! A simulated agent: `start`, edit, `land` (resolving conflicts), `release`, over and over.
//!
//! Every action is a real `jig` process. Whatever an agent is told by the server is written to the
//! shared [`Journal`] so the audit can compare it with the trunk afterwards.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jig_types::Hash;

use crate::cmd::{Jig, Out};
use crate::rng::Rng;
use crate::stats::Latencies;
use crate::synth::{
    SHARED_FILES, diff_trees, edit_body, is_ignored, list_files, shared_path, tree_hashes, zone_dir,
};

/// What an agent knows about one land attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The request was (or may have been) sent and nothing is known yet.
    Pending,
    /// The server answered with success: the change is `@N`.
    Landed(u64),
    /// The server answered "nothing to land" (the change was already in the trunk, or empty).
    AlreadyIn,
    /// The server answered with an error: the trunk must not contain this attempt.
    Rejected,
    /// The agent gave up without an answer (server unavailable): present or absent, but never partial.
    Unknown,
}

/// One land attempt of one agent.
#[derive(Debug, Clone)]
pub struct LandRecord {
    /// Agent number.
    pub agent: usize,
    /// Cycle number.
    pub cycle: usize,
    /// Attempt number inside the cycle (a conflict starts the next attempt).
    pub attempt: usize,
    /// The unique motive sent with the land.
    pub motive: String,
    /// What the agent wrote: path to the content hash, `None` for a deletion.
    pub expected: BTreeMap<String, Option<Hash>>,
    /// What came back.
    pub outcome: Outcome,
}

/// Every land attempt of every agent, shared with the thread that audits the trunk.
#[derive(Debug, Default)]
pub struct Journal {
    inner: Mutex<Vec<LandRecord>>,
}

impl Journal {
    /// Records an attempt before it is sent; returns its index.
    pub fn begin(&self, record: LandRecord) -> usize {
        let mut v = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        v.push(record);
        v.len() - 1
    }

    /// Sets the outcome of attempt `index`.
    pub fn finish(&self, index: usize, outcome: Outcome) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())[index].outcome = outcome;
    }

    /// A copy of everything recorded so far.
    pub fn snapshot(&self) -> Vec<LandRecord> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Things that went wrong, as sentences; a clean run has none.
#[derive(Debug, Default)]
pub struct Violations {
    inner: Mutex<Vec<String>>,
}

impl Violations {
    /// Adds one violation.
    pub fn push(&self, message: impl Into<String>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(message.into());
    }

    /// Everything reported so far.
    pub fn all(&self) -> Vec<String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// How long an agent keeps working.
#[derive(Debug, Clone, Copy)]
pub enum Plan {
    /// Exactly this many cycles.
    Cycles(usize),
    /// At least `min_cycles`, then until `stop` is set (the current cycle is always finished).
    UntilStopped {
        /// Cycles done before `stop` is looked at.
        min_cycles: usize,
    },
}

/// Tunables of an agent.
#[derive(Debug, Clone, Copy)]
pub struct AgentSettings {
    /// Files edited per cycle.
    pub edits_per_cycle: usize,
    /// Land attempts per cycle before the agent gives up.
    pub max_attempts: usize,
    /// How many times an operation answered "retry later" (exit 5) is repeated.
    pub retry_limit: usize,
    /// Compare each folder with the trunk right after `start`.
    pub verify_folders: bool,
}

impl Default for AgentSettings {
    fn default() -> Self {
        AgentSettings {
            edits_per_cycle: 3,
            max_attempts: 6,
            retry_limit: 80,
            verify_folders: true,
        }
    }
}

/// What every agent thread shares.
pub struct Shared<'a> {
    /// The client launcher.
    pub jig: &'a Jig,
    /// The project name.
    pub project: &'a str,
    /// Where land attempts are recorded.
    pub journal: &'a Journal,
    /// Where problems are reported.
    pub violations: &'a Violations,
    /// Scratch directory for exports.
    pub scratch: &'a Path,
    /// Set to ask `Plan::UntilStopped` agents to finish.
    pub stop: &'a AtomicBool,
}

/// What one agent did.
#[derive(Debug, Default)]
pub struct AgentStats {
    /// Cycles finished.
    pub cycles: usize,
    /// Lands answered with `@N`.
    pub landed: usize,
    /// Lands answered "nothing to land".
    pub already_in: usize,
    /// Lands answered `Conflict`.
    pub conflicts: usize,
    /// `jig resolve` calls.
    pub resolves: usize,
    /// Cycles that ended without landing after `max_attempts`.
    pub gave_up: usize,
    /// Operations repeated because `jig` exited with 5 (server busy or unavailable).
    pub retries: usize,
    /// Folders compared with the trunk after `start`.
    pub folders_verified: usize,
    /// `jig resolve` calls whose retry after a server crash found the conflict already closed.
    pub resolve_replays: usize,
    /// Latencies of the operations.
    pub latencies: Latencies,
}

impl AgentStats {
    /// Adds the counts and latencies of `other` to these.
    pub fn absorb(&mut self, other: AgentStats) {
        self.cycles += other.cycles;
        self.landed += other.landed;
        self.already_in += other.already_in;
        self.conflicts += other.conflicts;
        self.resolves += other.resolves;
        self.gave_up += other.gave_up;
        self.retries += other.retries;
        self.folders_verified += other.folders_verified;
        self.resolve_replays += other.resolve_replays;
        self.latencies.merge(other.latencies);
    }
}

/// Runs one agent to completion.
pub fn run_agent(
    shared: &Shared<'_>,
    id: usize,
    plan: Plan,
    seed: u64,
    settings: AgentSettings,
) -> AgentStats {
    let mut worker = Worker {
        shared,
        jig: shared.jig.as_agent(&format!("agent-{id:02}")),
        id,
        rng: Rng::new(seed ^ ((id as u64 + 1) << 32)),
        settings,
        stats: AgentStats::default(),
        resolves: 0,
    };
    let mut cycle = 0;
    loop {
        match plan {
            Plan::Cycles(n) if cycle >= n => break,
            Plan::UntilStopped { min_cycles }
                if cycle >= min_cycles && shared.stop.load(Ordering::Relaxed) =>
            {
                break;
            }
            _ => {}
        }
        worker.cycle(cycle);
        worker.stats.cycles += 1;
        cycle += 1;
    }
    worker.stats
}

struct Worker<'a> {
    shared: &'a Shared<'a>,
    jig: Jig,
    id: usize,
    rng: Rng,
    settings: AgentSettings,
    stats: AgentStats,
    resolves: usize,
}

type Expected = BTreeMap<String, Option<Hash>>;

impl Worker<'_> {
    fn violation(&self, cycle: usize, message: impl std::fmt::Display) {
        self.shared
            .violations
            .push(format!("agent {} cycle {cycle}: {message}", self.id));
    }

    /// Runs `jig`, repeating while it exits with 5; returns the last output and the repeats.
    fn call(&mut self, cwd: &Path, args: &[&str], op: &'static str) -> (Out, usize) {
        let mut retries = 0;
        loop {
            let out = self.jig.run(cwd, args);
            if out.code != 5 || retries >= self.settings.retry_limit {
                if out.code != 5 {
                    self.stats.latencies.record(op, out.elapsed);
                }
                return (out, retries);
            }
            retries += 1;
            self.stats.retries += 1;
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn cycle(&mut self, cycle: usize) {
        let task = format!("agent-{:02}-cycle-{cycle}", self.id);
        let scratch = self.shared.scratch.to_path_buf();
        let (out, _) = self.call(
            &scratch,
            &["start", "--json", "--project", self.shared.project, &task],
            "start",
        );
        if out.code != 0 {
            self.violation(
                cycle,
                format!("start failed ({}): {}", out.code, out.stdout.trim()),
            );
            return;
        }
        let result = out.result();
        let (Some(path), Some(status), Some(base_tx)) = (
            result["path"].as_str(),
            result["status"].as_str(),
            result["base_tx"].as_u64(),
        ) else {
            self.violation(
                cycle,
                format!("start gave an unreadable answer: {}", out.stdout.trim()),
            );
            return;
        };
        match status {
            "created" => self.stats.latencies.record("start_new", out.elapsed),
            "reused" => self.stats.latencies.record("start_reuse", out.elapsed),
            _ => {}
        }
        let folder = PathBuf::from(path);
        if self.settings.verify_folders && status != "existing" {
            self.verify_folder(cycle, &folder, base_tx);
        }
        let expected = self.edit(&folder, cycle);
        self.land(&folder, cycle, expected);
        let (out, _) = self.call(&folder, &["release", "--json"], "release");
        if out.code != 0 {
            self.violation(
                cycle,
                format!("release failed ({}): {}", out.code, out.stdout.trim()),
            );
        }
    }

    /// The folder must equal the trunk at `base_tx` (ignored files aside).
    fn verify_folder(&mut self, cycle: usize, folder: &Path, base_tx: u64) {
        let export = self.shared.scratch.join(format!("exp-{:02}", self.id));
        let tx = format!("@{base_tx}");
        let dest = export.to_string_lossy().into_owned();
        let mut attempts = 0;
        let out = loop {
            // An export cut short by a dead server leaves a partial directory: start from nothing.
            let _ = std::fs::remove_dir_all(&export);
            let out = self.jig.run(folder, &["export", "--json", &tx, &dest]);
            if out.code != 5 || attempts >= self.settings.retry_limit {
                break out;
            }
            attempts += 1;
            self.stats.retries += 1;
            std::thread::sleep(Duration::from_millis(100));
        };
        self.stats.latencies.record("export", out.elapsed);
        if out.code != 0 {
            self.violation(
                cycle,
                format!("export {tx} failed ({}): {}", out.code, out.stdout.trim()),
            );
            return;
        }
        let in_folder = tree_hashes(folder, &is_ignored);
        let in_trunk = tree_hashes(&export, &|_| false);
        let _ = std::fs::remove_dir_all(&export);
        self.stats.folders_verified += 1;
        let differences = diff_trees(&in_folder, &in_trunk);
        if !differences.is_empty() {
            self.violation(
                cycle,
                format!(
                    "the folder {} differs from the trunk {tx} after start: {differences:?}",
                    folder.display()
                ),
            );
        }
    }

    /// Edits files in the folder (80 % in the agent's zone, 20 % in the shared pool).
    fn edit(&mut self, folder: &Path, cycle: usize) -> Expected {
        let mut expected = Expected::new();
        let own: Vec<String> = list_files(folder, &zone_dir(self.id))
            .into_iter()
            .filter(|p| !is_ignored(p))
            .collect();
        for edit in 0..self.settings.edits_per_cycle {
            let shared_edit = self.rng.chance(20);
            let (path, delete) = if shared_edit {
                (
                    shared_path(self.rng.below(SHARED_FILES as u64) as usize),
                    false,
                )
            } else {
                let fresh = format!("{}/new/c{cycle}e{edit}.txt", zone_dir(self.id));
                match self.rng.below(10) {
                    0 if own.len() > 3 => {
                        (own[self.rng.below(own.len() as u64) as usize].clone(), true)
                    }
                    1 | 2 => (fresh, false),
                    _ if own.is_empty() => (fresh, false),
                    _ => (
                        own[self.rng.below(own.len() as u64) as usize].clone(),
                        false,
                    ),
                }
            };
            if expected.contains_key(&path) {
                continue;
            }
            let target = folder.join(&path);
            if delete {
                if std::fs::remove_file(&target).is_ok() {
                    expected.insert(path, None);
                }
                continue;
            }
            let nonce = self.rng.next_u64();
            let bytes = edit_body(&path, self.id, cycle, edit, nonce);
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(&target, &bytes).is_ok() {
                expected.insert(path, Some(Hash::of(&bytes)));
            }
        }
        let _ = std::fs::write(
            folder.join(format!("scratch-{:02}.log", self.id)),
            b"ignored\n",
        );
        expected
    }

    /// Lands the draft, resolving conflicts (alternating `--mine` and `--theirs`) up to `max_attempts`.
    ///
    /// The agent expects to land what it wrote except the paths it gave up with `--theirs`; every
    /// other file must still hold exactly what it wrote, or the server changed it behind its back.
    fn land(&mut self, folder: &Path, cycle: usize, written: Expected) {
        let mut given_up: BTreeSet<String> = BTreeSet::new();
        for attempt in 0..self.settings.max_attempts {
            let expected: Expected = written
                .iter()
                .filter(|(path, _)| !given_up.contains(*path))
                .map(|(path, hash)| (path.clone(), *hash))
                .collect();
            for (path, hash) in &expected {
                let current = std::fs::read(folder.join(path)).ok().map(|b| Hash::of(&b));
                if current != *hash {
                    self.violation(
                        cycle,
                        format!("{path} no longer holds what the agent wrote"),
                    );
                }
            }
            let motive = format!("a{:02}/c{cycle}/t{attempt}", self.id);
            let index = self.shared.journal.begin(LandRecord {
                agent: self.id,
                cycle,
                attempt,
                motive: motive.clone(),
                expected: expected.clone(),
                outcome: Outcome::Pending,
            });
            let (out, retries) = self.call(folder, &["land", "--json", &motive], "land");
            let outcome = match out.code {
                0 if out.result()["landed"] == true => {
                    self.stats.landed += 1;
                    Outcome::Landed(out.result()["tx"].as_u64().unwrap_or(0))
                }
                0 => {
                    self.stats.already_in += 1;
                    if retries == 0 && !expected.is_empty() {
                        self.violation(
                            cycle,
                            format!("land said there was nothing to land: {}", out.stdout.trim()),
                        );
                    }
                    Outcome::AlreadyIn
                }
                3 => {
                    self.stats.conflicts += 1;
                    Outcome::Rejected
                }
                5 => Outcome::Unknown,
                code => {
                    self.violation(
                        cycle,
                        format!(
                            "land failed with {code}: {} {}",
                            out.stdout.trim(),
                            out.stderr.trim()
                        ),
                    );
                    Outcome::Rejected
                }
            };
            self.shared.journal.finish(index, outcome.clone());
            match outcome {
                Outcome::Landed(_) | Outcome::AlreadyIn | Outcome::Unknown => return,
                _ if out.code != 3 => return,
                _ => {}
            }
            self.resolve_conflicts(folder, cycle, &mut given_up);
        }
        self.stats.gave_up += 1;
    }

    /// `jig sync`, then `jig resolve` for every conflict the sync reports.
    fn resolve_conflicts(&mut self, folder: &Path, cycle: usize, given_up: &mut BTreeSet<String>) {
        let (out, _) = self.call(folder, &["sync", "--json"], "sync");
        if out.code != 0 && out.code != 3 {
            self.violation(
                cycle,
                format!("sync failed with {}: {}", out.code, out.stdout.trim()),
            );
            return;
        }
        let conflicts: Vec<String> = out.result()["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["path"].as_str().map(str::to_string))
            .collect();
        for path in conflicts {
            let take = if self.resolves.is_multiple_of(2) {
                "--mine"
            } else {
                "--theirs"
            };
            self.resolves += 1;
            let (out, retries) = self.call(folder, &["resolve", "--json", &path, take], "resolve");
            self.stats.resolves += 1;
            if out.code == 2 && retries > 0 {
                // The server died after closing the conflict and before remembering the answer, so the
                // retried request found nothing to resolve; the next `land` shows the true state.
                self.stats.resolve_replays += 1;
                if take == "--theirs" {
                    given_up.insert(path);
                }
            } else if out.code != 0 {
                self.violation(
                    cycle,
                    format!(
                        "resolve {path} {take} failed with {}: {}",
                        out.code,
                        out.stdout.trim()
                    ),
                );
            } else if take == "--theirs" {
                given_up.insert(path);
            }
        }
    }
}
