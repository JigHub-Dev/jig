//! F4: the trunk verifier, `@verde`, culprit search, automatic reversion, incidents and notices
//! (contract `docs/F4-CONTRATO.md`).

mod failure;
mod green;
mod inbox;
mod notices;
mod ops;
mod provenance;
mod receipts;
mod remote_result;
mod runner;
mod runs;
mod settings;
pub(crate) mod state;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde_json::Value;

use crate::activity::ActivityLog;
use crate::config::ProjectConfig;
use crate::gate::Gate;
use crate::util::lock;

pub(crate) use failure::{failure_from_json, failure_json};
pub(crate) use ops::around;
pub(crate) use receipts::MARKER as RECEIPT_MARK;
pub(crate) use runner::{
    ExecPlan, Executed, Select, VERIFY_ID, VERIFY_SLOT, changed_lines, machine_quiet, start_all,
    start_if_serving,
};
pub use settings::{Mode, Verify, VerifySettings};

/// What the verifier is doing right now (published in the panel).
#[derive(Debug, Clone)]
pub(crate) struct Running {
    pub phase: &'static str,
    pub tip: u64,
    pub since_ms: u64,
    pub runs: u64,
}

/// The reversions the log holds, found by scanning it once and then only what is new.
#[derive(Debug, Default)]
pub(crate) struct RevertIndex {
    pub scanned_to: u64,
    /// `(revert tx, reverted tx)` in log order.
    pub list: Vec<(u64, u64)>,
}

#[derive(Debug, Default)]
struct Wake {
    forced: bool,
}

/// The manifest a `health` answer was worked out for, and the `(group, pattern)` pairs that name no file in it.
pub(crate) type Unmatched = (jig_types::Hash, Vec<(String, String)>);

/// The in-memory side of the verifier of one project.
#[derive(Debug, Default)]
pub(crate) struct Runtime {
    pub state: Mutex<Option<state::State>>,
    /// The last answer of `in_force` and what it was worked out from: it is asked for every few
    /// hundred milliseconds, and it reads records and configurations.
    pub(crate) in_force: Mutex<Option<(green::Asked, green::InForce)>>,
    /// The `(group, unless_changed pattern)` that name no file of the tree of this manifest, for
    /// `health`. One entry per project, replaced when the tip has another manifest and dropped with
    /// the project. It cannot be stale: the hash is of the whole tree, `jig.toml` included, and is
    /// read from the tip on every ask. Nobody sees more by it: it is what `health` already says.
    pub(crate) unmatched: Mutex<Option<Unmatched>>,
    pub running: Mutex<Option<Running>>,
    /// The runner of the run about to be noted in the history (P16 R5); `None` for the embedded one.
    pub ran_by: Mutex<Option<serde_json::Value>>,
    /// What runners said in the round in progress.
    pub said: Mutex<Vec<String>>,
    /// What each run of the round in progress was for (and of the one a reversion chains after it).
    pub breakdown: Mutex<Vec<serde_json::Value>>,
    /// The next round continues this one: its runs add to the same breakdown.
    pub chained: AtomicBool,
    /// The runners that answered in it.
    pub reporters: Mutex<std::collections::BTreeSet<String>>,
    pub reverts: Mutex<RevertIndex>,
    pub started: AtomicBool,
    /// A forced verification asked for the full battery (`jig verify --now --full`); taken when the round starts.
    pub full_wanted: AtomicBool,
    /// Whether the round in progress (or the last one) ran the full battery: an incident it opens is a full one.
    pub round_full: AtomicBool,
    /// Verification rounds that ended (a caller that forced one waits for this to move).
    pub rounds: AtomicU64,
    /// Set by `jig verify --cancel` while a round runs: its commands are killed and it blames nobody.
    pub cancel: AtomicBool,
    /// Rounds that ended because they were cancelled.
    pub cancelled: AtomicU64,
    /// The tip of the cancelled round: an `idle` verifier does not start it again until the machine
    /// has been busy or the tip has moved; a `continuous` one, until the tip has moved.
    pub hold: Mutex<Option<u64>>,
    /// Whether the battery of the round in progress runs at low priority (`mode = "idle"`).
    pub nice: AtomicBool,
    /// The tip of the last verification round that ended (green or not).
    pub attempted: AtomicU64,
    /// While the battery of a `full_when_idle` run goes, the tip it is about; 0 otherwise.
    pub idle_full: AtomicU64,
    /// Set with `cancel` when a new change takes over from that run.
    pub preempted: AtomicBool,
    /// Consecutive errors of the loop (the wait between tries grows with it).
    pub errors: AtomicU32,
    pub last_end: Mutex<Option<Instant>>,
    /// The last failure of `[verify] busy_when` that was noted (so it is not noted on every poll).
    pub busy_note: Mutex<Option<String>>,
    /// Serializes the delivery of notices (read cursor, send, move cursor).
    pub cursor_lock: Mutex<()>,
    wake: Mutex<Wake>,
    /// The task that looks at the tip, once the trunk is served.
    pub task: OnceLock<crate::background::Handle>,
    /// The one that retries approved changes that have not entered.
    pub approvals: OnceLock<crate::background::Handle>,
}

impl Runtime {
    /// Wakes the verifier: the tip may have moved.
    pub fn notify(&self) {
        if let Some(task) = self.task.get() {
            task.wake();
        }
    }

    /// Wakes the verifier and makes it run even if the tip was already verified or the pause has not passed.
    pub fn force(&self) {
        lock(&self.wake).forced = true;
        self.notify();
    }

    /// Asks for a forced round that runs the full battery whatever the tip's fast level says.
    pub fn force_full(&self) {
        self.full_wanted.store(true, Ordering::SeqCst);
        self.force();
    }

    /// Keeps a forced round pending without waking the verifier.
    pub fn keep_forced(&self) {
        lock(&self.wake).forced = true;
    }

    /// Takes the "forced" flag.
    pub fn take_forced(&self) -> bool {
        std::mem::take(&mut lock(&self.wake).forced)
    }
}

/// Everything F4 adds to a [`crate::project::Project`].
#[derive(Debug, Default)]
pub(crate) struct Ext {
    /// The door `gc` closes.
    pub gate: Gate,
    /// The verifier.
    pub verify: Runtime,
    /// What differs between the programs that carry this engine.
    pub hooks: crate::hooks::Hooks,
    /// The rules this program serves the project under.
    pub policy: crate::policy::EnginePolicy,
    /// `[projects.<name>.sandbox] unconfined`: `jig.toml` may turn the isolation off.
    pub unconfined: bool,
    /// When the server that serves this trunk started (0: none does).
    pub server_since_ms: u64,
    /// An ignored `sandbox = false` was already written to the activity log.
    pub unconfined_warned: AtomicBool,
    /// The server's queue of runner jobs, shared by every project (P16).
    pub runners: std::sync::OnceLock<Arc<jig_runner::queue::Queue>>,
    /// The repairer (F11).
    pub repair: crate::repair::RepairRuntime,
    activity: Mutex<Option<Arc<ActivityLog>>>,
    /// The event diary (P4.1), opened on first use.
    pub(crate) events: std::sync::OnceLock<crate::events::EventLog>,
    /// The markers (P2), opened on first use.
    pub(crate) markers: crate::markers_ops::MarkerSlot,
    cfg: Mutex<Option<(u64, Arc<ProjectConfig>)>>,
}

impl Ext {
    /// Where this project's events go.
    pub fn set_activity(&self, log: Arc<ActivityLog>) {
        *lock(&self.activity) = Some(log);
    }

    /// Appends an event to the activity log, when there is one.
    pub fn event(&self, event: Value) {
        if let Some(log) = lock(&self.activity).as_ref() {
            log.event(event);
        }
    }

    /// The configuration of the tip `tip`, parsed once per tip.
    pub fn cached_config(&self, tip: u64) -> Option<Arc<ProjectConfig>> {
        lock(&self.cfg)
            .as_ref()
            .filter(|(t, _)| *t == tip)
            .map(|(_, c)| Arc::clone(c))
    }

    /// Remembers the configuration of the tip `tip`.
    pub fn remember_config(&self, tip: u64, cfg: Arc<ProjectConfig>) {
        *lock(&self.cfg) = Some((tip, cfg));
    }
}

/// Whether the server of `project` is accepting connections. Per server: the threads started then
/// hold the project, and with it the lock of its trunk, for as long as they run.
pub(crate) fn serving(project: &crate::project::Project) -> bool {
    project.ext.hooks.serving.load(Ordering::SeqCst)
}
