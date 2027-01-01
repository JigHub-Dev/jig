//! The verifier: the loop, the battery runs in the `.verify` folder, the culprit search and the
//! reversion (contract F4 §2 and §3).

use jig_types::tr;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jig_core::{Glob, RegenRequest, diff};
use jig_runner::exec::{Battery, Task};
use jig_runner::queue::{
    GROUPS_LABEL, JobSpec, NewJob, Step, key_id, labels_cover, own_labels, required_labels,
};
use std::collections::BTreeSet;

use jig_heal::hint_scores;
use jig_heal::{
    Decision, FailedTest, Failure, Location, Probe, Reason, Undo, Without, World, auto_rerun,
    detect, expand_rerun, failing_tests, files_touching, investigate_with, last_touching, layout,
    nothing_to_run, parse_failure, pick_hint, resolve_file, restrict, split_groups,
    static_error_files, strong_suspects, summarize, undo_change,
};
use jig_types::{
    Author, ChangeOp, Entry, ErrorCode, Hash, JigError, Manifest, RelPath, TxId, TxKind, TxRecord,
};
use serde_json::{Value, json};

use super::green::{NotRun, RoundInfo, kind_text};
use super::receipts::{self, RunReceipt};
use super::remote_result;
use super::settings::GreenLevel;
use super::state::{
    self, ClosedIncident, Dismissal, Flaky, Green, Incident, Inconclusive, LastRun, Responsible,
    clip,
};
use super::{Mode, Running, Verify};
use crate::affected::{shell_quote, zone_exports};
use crate::background::{self, Lane, Next};
use crate::config::ProjectConfig;
use crate::land::validate_config_change;
use crate::project::Project;
use crate::rulemerge::MergeKit;
use crate::run::CommandOutcome;
use crate::server::Server;
use crate::util::{Result, lock, now_ms};

/// Identifier of the verifier folder's card (no listing shows it).
pub(crate) const VERIFY_ID: &str = "_verify";
/// Name of the verifier folder inside the project's folders root.
const VERIFY_DIR: &str = ".verify";
/// The slot (port range) of the verifier folder: far from the agents' slots.
pub(crate) const VERIFY_SLOT: u32 = 999;
/// Bytes of failing output kept in reports and incidents.
const OUTPUT_KEEP: usize = 4000;
/// How many tests a report lists.
const TESTS_KEEP: usize = 20;
/// How many times a reversion is recalculated when the tip keeps moving.
const REVERT_ATTEMPTS: usize = 3;
/// Longest motive of a reversion record.
const MOTIVE_KEEP: usize = 300;
/// How often approved changes that did not enter are tried again.
const APPROVALS_RETRY: Duration = Duration::from_secs(20);
/// Reversions the panel lists.
const PANEL_REVERTS: usize = 20;
/// The first wait after an error of the verifier; it doubles with each consecutive one.
const ERROR_WAIT: Duration = Duration::from_secs(2);
/// How often a verifier with nothing to do looks by itself. What gives it something (a change that
/// entered, a request to run, rules accepted) wakes it; this only covers a wake-up that was missed.
const SWEEP: Duration = Duration::from_secs(120);
/// How often an `idle` verifier looks at the machine.
const IDLE_POLL: Duration = Duration::from_secs(5);
/// The longest wait between two tries after consecutive errors.
const ERROR_WAIT_MAX: Duration = Duration::from_secs(600);

/// `details.reason` of the error that ends a cancelled round.
const CANCELLED: &str = "verify_cancelled";

// lang:begin
fn cancelled_error() -> JigError {
    JigError::new(
        ErrorCode::Busy,
        tr!(es: "la corrida del verificador se canceló (jig verify --cancel)", en: "the verifier run was cancelled (jig verify --cancel)"),
    )
    .with_details(json!({"reason": CANCELLED}))
}
// lang:end

/// Whether a failed run says nothing about the code: it hit its time limit, the command was not
/// found or not executable, or a signal killed it (review RB9). Never a reason to blame a change.
pub(crate) fn no_signal(out: &CommandOutcome) -> bool {
    out.timed_out
        || matches!(out.exit_code, 126 | 127)
        || out.exit_code < 0
        || (129..=159).contains(&out.exit_code)
}

/// Whether an `idle` verifier may run now: no `land` or `check` in progress and the load (when the
/// system says it) sustained below the project's threshold: BOTH the one- and the five-minute average
/// must be below it, so a lull between two heavy runs does not count as quiet. It never competes with
/// the agents.
pub(crate) fn machine_quiet(land_in_progress: bool, load: Option<(f64, f64)>, below: f64) -> bool {
    !land_in_progress && load.is_none_or(|(one, five)| one < below && five < below)
}

/// The longest `[verify] busy_when` may run.
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// What the project's own "busy" command said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Load {
    /// Exit code 0: the machine is busy, do not start.
    Occupied,
    /// Any other normal exit code: free.
    Free,
    /// It could not be run: counts as free; the text is noted.
    Failed(String),
}

/// Reads the outcome of `busy_when`: 0 is busy, another code is free, and a command that could not run
/// (spawn error, time limit, `126`/`127`, a signal) is free with a note.
pub(crate) fn busy_verdict(ran: Result<CommandOutcome>) -> Load {
    match ran {
        Err(e) => Load::Failed(format!("no se pudo ejecutar: {e}")),
        Ok(o) if o.timed_out => Load::Failed("superó su tiempo máximo".into()),
        Ok(o) if matches!(o.exit_code, 126 | 127) => Load::Failed(format!(
            "no se encontró o no es ejecutable (código {})",
            o.exit_code
        )),
        Ok(o) if o.exit_code < 0 || (129..=159).contains(&o.exit_code) => {
            Load::Failed("lo mató una señal".into())
        }
        Ok(o) if o.exit_code == 0 => Load::Occupied,
        Ok(_) => Load::Free,
    }
}

/// How long the verifier waits after `errors` consecutive errors.
pub(crate) fn error_wait(errors: u32) -> Duration {
    ERROR_WAIT
        .saturating_mul(1u32 << errors.saturating_sub(1).min(16))
        .min(ERROR_WAIT_MAX)
}

/// Fault injection for the crash tests: the process dies at the named point when `JIG_FAULT` says so.
fn crash_point(name: &str) {
    if std::env::var("JIG_FAULT").is_ok_and(|v| v == name) {
        std::process::abort();
    }
}

/// Starts the verifier of every open project (the server is about to accept connections).
pub(crate) fn start_all(server: &Server) {
    for project in server.opened_instances() {
        start_if_serving(&project);
    }
}

/// Starts the verifier of `project` once, when the server is serving.
pub(crate) fn start_if_serving(project: &Arc<Project>) {
    // A replica's trunk is judged in its server.
    if !super::serving(project)
        || project.ext.hooks.upstream.written_elsewhere(project)
        || project
            .ext
            .verify
            .started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    let p = Arc::clone(project);
    let mut first = true;
    let task = background::spawn(
        Lane::Verify,
        crate::trunks::rank_of(project.trunk()),
        None,
        move || {
            if std::mem::take(&mut first) {
                p.reconcile();
            }
            p.verifier_step()
        },
    );
    // Woken only once it can be: a change that enters in between is not missed.
    let _ = project.ext.verify.task.set(task);
    task.wake();
    project.ext.hooks.verify.started(project);
    // Approved changes that could not enter (a trunk that moved too fast) are tried again now and
    // then, not only when the server starts (review RB17). With none waiting it sleeps: `approve`
    // wakes it.
    let p = Arc::clone(project);
    let task = background::spawn(Lane::Approvals, 0, None, move || p.approvals_step());
    let _ = project.ext.verify.approvals.set(task);
    if project.has_approved_waiting() {
        task.wake_in(APPROVALS_RETRY);
    }
}

pub(crate) fn changed_lines(from: &Manifest, to: &Manifest) -> Vec<String> {
    diff(from, to)
        .iter()
        .map(|c| {
            let op = match c.op {
                ChangeOp::Add(_) => 'A',
                ChangeOp::Modify { .. } => 'M',
                ChangeOp::Delete(_) => 'D',
            };
            format!("{op}\t{}", c.path.as_str())
        })
        .collect()
}

/// The project's configuration file, relative to the root.
const CONFIG_FILE: &str = "jig.toml";

/// Whether any changed path (`A|M|D<TAB>path`) matches one of `globs`.
fn any_changed(globs: &[String], changed: &[String]) -> bool {
    let globs = group_globs(globs);
    changed
        .iter()
        .map(|l| l.split_once('\t').map_or(l.as_str(), |(_, p)| p))
        .any(|p| under(&globs, p))
}

/// The globs of an `unless_changed`: a pattern also names what is under it, so a bare directory means
/// `dir/**`. Case is ignored: on a disk that folds it, two spellings are one file, and matching too much
/// only runs more tests.
pub(crate) fn group_globs(patterns: &[String]) -> Vec<Glob> {
    patterns
        .iter()
        .flat_map(|p| {
            let p = p.to_lowercase();
            [format!("{p}/**"), p]
        })
        .filter_map(|p| Glob::new(&p).ok())
        .collect()
}

pub(crate) fn under(globs: &[Glob], path: &str) -> bool {
    let path = path.to_lowercase();
    globs.iter().any(|g| g.matches(&path))
}

/// Whether two versions of `jig.toml` run the same battery: they differ, at most, in when and how often
/// the verifier runs it.
fn same_battery(before: &str, after: &str) -> bool {
    const SCHEDULE: [&str; 7] = [
        "full_when_idle",
        "mode",
        "idle_load_below",
        "poll_ms",
        "min_pause_s",
        "full_every",
        "max_search_runs",
    ];
    let strip = |text: &str| {
        let mut value: toml::Value = toml::from_str(text).ok()?;
        if let Some(verify) = value.get_mut("verify").and_then(toml::Value::as_table_mut) {
            for key in SCHEDULE {
                verify.remove(key);
            }
        }
        Some(value)
    };
    strip(before).is_some_and(|a| strip(after) == Some(a))
}

fn responsible_of(record: &TxRecord) -> Responsible {
    Responsible {
        agent: record.author.agent.clone(),
        folder: record.folder.as_ref().map(|f| f.0.clone()),
        tx: record.id.0,
        motive: record.motive.clone(),
        task: record.task.clone(),
    }
}

/// How the battery will be run on a tree.
pub(crate) enum What<'a> {
    /// Exactly this command.
    Command {
        command: &'a str,
        timeout: Duration,
        scope: &'static str,
    },
    /// The verifier's choice between the full battery and what `affected` picks.
    Select(Select<'a>),
    /// Only ask `affected` whether the paths of the selection reach anything: `scope` is `unchanged` when not.
    Ask(Select<'a>),
    /// Only materialize the tree (and regenerate); run `check` when given.
    Check {
        command: Option<&'a str>,
        timeout: Duration,
    },
}

pub(crate) struct Select<'a> {
    pub(crate) v: &'a Verify,
    pub(crate) changed: &'a [String],
    pub(crate) base_tx: u64,
    pub(crate) tip_tx: u64,
    pub(crate) full_due: bool,
    /// The commands of the test groups this run includes.
    pub(crate) groups: Vec<String>,
}

/// What `said` of a held change tells that a client decides on. Written and read here, so that the
/// text and its code cannot part.
const CONFIG_ONLY: &str = "solo cambia jig.toml";
const NOT_CONFIRMED: &str = " no lo confirma: ";
const SAME_RESPONSIBLE: &str =
    "todos los runners comparten responsable; ver `trust_own_org_runners`";

/// `said_code`: one entry for each line of `said`, `null` for those that are only to be read.
fn said_codes(said: &[String]) -> Value {
    said.iter()
        .map(|line| match line.as_str() {
            CONFIG_ONLY => json!("config_only"),
            SAME_RESPONSIBLE => json!("same_responsible"),
            _ if line.contains(NOT_CONFIRMED) => json!("not_confirmed"),
            _ => Value::Null,
        })
        .collect()
}

impl What<'_> {
    /// What the executor (`jig_runner::exec`, the same for every runner) is asked to do, and the scope
    /// a plain command was given.
    pub(crate) fn task(&self, cfg: &ProjectConfig) -> (Task, &'static str) {
        match self {
            What::Command {
                command,
                timeout,
                scope,
            } => (
                Task::Command {
                    line: (*command).to_string(),
                    timeout_ms: millis(*timeout),
                },
                *scope,
            ),
            What::Check { command, timeout } => (
                Task::Check {
                    command: command.map(str::to_string),
                    timeout_ms: millis(*timeout),
                },
                "check",
            ),
            What::Ask(s) => (Task::Ask(s.battery(cfg, false)), "full"),
            What::Select(s) => (Task::Select(s.battery(cfg, s.base_tx == 0)), "full"),
        }
    }
}

impl Select<'_> {
    fn battery(&self, cfg: &ProjectConfig, unknown: bool) -> Battery {
        let zones = cfg.zone_list().unwrap_or_default();
        Battery {
            command: self.v.command.clone(),
            groups: self.groups.clone(),
            affected: self.v.affected.clone(),
            run_affected: self.v.run_affected.clone(),
            run_touched: self.v.run_touched.clone(),
            repeat: self.v.repeat_touched,
            timeout_ms: millis(self.v.timeout),
            affected_timeout_ms: millis(self.v.affected_timeout),
            changed: self.changed.to_vec(),
            base_tx: self.base_tx,
            tip_tx: self.tip_tx,
            zone_env: zone_exports(&zones, self.changed, unknown),
            full_due: self.full_due,
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) struct ExecPlan<'a> {
    pub(crate) tree: &'a Manifest,
    pub(crate) regen: &'a [RegenRequest],
    pub(crate) what: What<'a>,
}

/// What a session in the verifier folder produced.
pub(crate) struct Executed {
    pub(crate) regenerated: Vec<(RelPath, Option<Entry>)>,
    /// `None` when nothing was run (`NONE`, or only materializing).
    pub(crate) run: Option<CommandOutcome>,
    pub(crate) command: String,
    /// What the receipt of this run records; not `command` when a runner ran only a selection.
    pub(crate) ran_as: String,
    pub(crate) scope: &'static str,
    /// Why `affected` was not used, when it was configured and ignored.
    pub(crate) fallback: Option<String>,
    /// The packages `affected` picked.
    pub(crate) selected: Vec<String>,
    /// Shell `export`s that went before the command (zones touched, selection): the repeat gets them too.
    pub(crate) env: String,
    /// The runner that ran it; `None` when the server did.
    pub(crate) by: Option<String>,
}

impl Project {
    // ---- small pieces ----

    /// The command line the verifier runs: at low priority when the round is an `idle` one.
    pub(crate) fn niced(&self, command: &str) -> String {
        if self
            .ext
            .verify
            .nice
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            format!("nice -n 15 sh -c {}", shell_quote(command))
        } else {
            command.to_string()
        }
    }

    fn receipts(&self) -> PathBuf {
        self.receipts_dir()
    }

    /// A green receipt of the server for exactly this tree and command that still counts as evidence:
    /// never for a tree that is one of a reverted change (contract F12 §1, rule b).
    pub(crate) fn green_receipt(&self, manifest: &Hash, command: &str) -> Option<String> {
        if self.is_reverted_tree(manifest) {
            return None;
        }
        receipts::find_green(&self.receipts(), manifest, command)
    }

    /// Whether `manifest` is the tree some reverted change left when it entered.
    pub(crate) fn is_reverted_tree(&self, manifest: &Hash) -> bool {
        let Ok(list) = self.reverts_in_force() else {
            return false;
        };
        list.iter().rev().take(500).any(|(_, of)| {
            self.store
                .record(TxId(*of))
                .is_ok_and(|r| &r.manifest == manifest)
        })
    }

    /// Invalidates for good the receipts of every tree from change `from` to `to` (they all held the culprit).
    fn taint_trees(&self, from: u64, to: u64, reason: &str) {
        let last = to.min(from.saturating_add(500));
        for id in from..=last {
            if let Ok(rec) = self.store.record(TxId(id)) {
                let _ = receipts::forget(&self.receipts(), &rec.manifest, reason, true);
            }
        }
    }

    /// `jig verify --forget-receipts [@N]`: the receipts of tree `@N` (all trees without `N`) stop being evidence.
    pub(crate) fn forget_receipts(&self, tx: Option<u64>) -> Result<Value> {
        const WHY: &str = "olvidado a mano (jig verify --forget-receipts)";
        let n = match tx {
            Some(t) => {
                let rec = self.store.record(TxId(t))?;
                receipts::forget(&self.receipts(), &rec.manifest, WHY, false)?;
                1
            }
            None => receipts::forget_all(&self.receipts(), WHY)?,
        };
        self.vevent(json!({"phase": "receipts_forgotten", "trees": n, "tx": tx}));
        Ok(json!({"forgotten": n, "tx": tx}))
    }

    /// The configuration of the current tip, parsed once per tip.
    pub(crate) fn cfg_cached(&self) -> Result<Arc<ProjectConfig>> {
        let tip = self.store.tip().0;
        if let Some(cfg) = self.ext.cached_config(tip) {
            return Ok(cfg);
        }
        let cfg = Arc::new(self.tip_config()?);
        self.ext.remember_config(tip, Arc::clone(&cfg));
        Ok(cfg)
    }

    /// Reads the verifier state (loading it on first use).
    pub(crate) fn vstate<T>(&self, f: impl FnOnce(&state::State) -> T) -> T {
        let mut slot = lock(&self.ext.verify.state);
        let st = slot.get_or_insert_with(|| state::load(self.store.dir()));
        f(st)
    }

    /// Changes the verifier state and writes it durably, then refreshes the panel file.
    pub(crate) fn update_state(&self, f: impl FnOnce(&mut state::State)) -> Result<()> {
        {
            let mut slot = lock(&self.ext.verify.state);
            let st = slot.get_or_insert_with(|| state::load(self.store.dir()));
            let mut next = st.clone();
            f(&mut next);
            state::save(self.store.dir(), &next)?;
            *st = next;
        }
        self.write_panel();
        Ok(())
    }

    fn set_running(&self, phase: &'static str, tip: u64, runs: u64) {
        let since = lock(&self.ext.verify.running)
            .as_ref()
            .map_or_else(now_ms, |r| r.since_ms);
        *lock(&self.ext.verify.running) = Some(Running {
            phase,
            tip,
            since_ms: since,
            runs,
        });
        self.write_panel();
    }

    /// How long the run in progress has taken; 0 with none (a proof that was already there).
    fn run_ms(&self) -> u64 {
        lock(&self.ext.verify.running)
            .as_ref()
            .map_or(0, |r| now_ms().saturating_sub(r.since_ms))
    }

    fn clear_running(&self) {
        *lock(&self.ext.verify.running) = None;
        self.write_panel();
    }

    /// Wakes the verifier: the tip moved.
    /// The verifier's settings under the rules in force.
    pub(crate) fn resolved(&self, cfg: &ProjectConfig) -> Option<Verify> {
        cfg.verify_under(&self.effective_rules(&cfg.rules()))
    }

    pub(crate) fn verify_notify(&self) {
        self.preempt_idle_full();
        self.ext.verify.notify();
    }

    /// A new change takes over from the run of `full_when_idle`: while its battery goes, what runs is
    /// killed and judges nobody. Once that battery has answered, what follows from it goes on.
    fn preempt_idle_full(&self) {
        let rt = &self.ext.verify;
        let running = rt.idle_full.load(std::sync::atomic::Ordering::SeqCst);
        if running != 0 && self.store.tip().0 != running {
            rt.preempted
                .store(true, std::sync::atomic::Ordering::SeqCst);
            rt.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Whether `full_when_idle` asks for the full battery on `tip`, which is already green: it lacks
    /// the full green, nothing is being landed and no full run was tried on it.
    fn idle_full_due(&self, v: &Verify, tip: u64) -> bool {
        v.full_when_idle
            && v.battery
            && !self.batcher.busy()
            && self.vstate(|s| {
                s.full_tried != Some(tip) && s.green_full.as_ref().is_none_or(|g| g.tx < tip)
            })
    }

    /// The panel F5 reads (contract §5).
    pub(crate) fn panel(&self) -> Result<Value> {
        let tip = self.store.tip().0;
        let cfg = self.cfg_cached()?;
        let st = self.vstate(Clone::clone);
        let running = lock(&self.ext.verify.running).clone();
        let reverts: Vec<Value> = self
            .revert_list()?
            .iter()
            .rev()
            .take(PANEL_REVERTS)
            .filter_map(|(r, of)| {
                let mut line = self.revert_summary(*r, *of).ok()?;
                line["incident_id"] = json!(state::incident_of_revert(
                    *r,
                    st.incident.as_ref(),
                    &st.history
                ));
                Some(line)
            })
            .collect();
        let asked = cfg.rules();
        let rules = self.effective_rules(&asked);
        let marker = |g: &state::Green| {
            // As recorded when it turned green; the receipt's, for one older than that.
            let runner = Some(g.runner.clone()).filter(|r| !r.is_null()).or_else(|| {
                g.run
                    .as_deref()
                    .map(|name| super::provenance::of_receipt(&self.receipts(), &g.manifest, name))
            });
            json!({"tx": g.tx, "manifest": g.manifest, "time_ms": g.time_ms, "scope": g.scope, "run": g.run,
                "kind": g.kind, "not_run": g.not_run, "previous_rules": g.previous_rules,
                "runner": runner,
                "receipt_ms": (g.scope == "receipt").then(|| g.run.as_deref().and_then(receipts::receipt_time)).flatten()})
        };
        let green = st.green.as_ref().map(marker);
        let green_full = st.green_full.as_ref().map(marker);
        let unverified = st.green.as_ref().map_or(tip, |g| tip.saturating_sub(g.tx));
        let unfull = st
            .green_full
            .as_ref()
            .map_or(tip, |g| tip.saturating_sub(g.tx));
        let jobs = self.ext.runners.get().map_or_else(Vec::new, |q| {
            q.jobs(self.base_name(), self.trunk(), now_ms())
        });
        let claimed = jobs.iter().filter(|j| j.state == "claimed").count();
        let queued = jobs.len() - claimed;
        // The oldest change nobody has tested: the first after the green.
        let since_ms = st.green.as_ref().map_or(1, |g| g.tx + 1);
        let since_ms = self
            .store
            .record_head(TxId(since_ms))
            .map(|r| r.time_unix_ms)
            .ok();
        let untested = (unverified > 0 && !self.embedded_may_run(&cfg) && !self.remote_ready(&cfg))
            .then(|| {
                let reason = match self.exec_off() {
                    Some("server_exec_off") => "server_exec_off",
                    Some(_) => "no_runner",
                    None => "no_matching_runner",
                };
                json!({"changes": unverified, "since_ms": since_ms, "reason": reason})
            });
        // Said when it matters: a runner is connected, or this server cannot run the battery itself.
        let runner_hint = self.no_group().filter(|_| {
            !self.embedded_may_run(&cfg)
                || self
                    .ext
                    .runners
                    .get()
                    .is_some_and(|q| !q.list(None, |_| true, now_ms()).0.is_empty())
        });
        Ok(json!({
            "runner_hint": runner_hint,
            "project": self.name,
            "queued": queued,
            "claimed": claimed,
            "jobs": jobs,
            "untested": untested,
            "can_run": self.can_verify(&cfg),
            "updated_ms": now_ms(),
            "enabled": cfg.verify.mode_resolved().is_some(),
            "mode": cfg.verify.mode_resolved().map_or("off", Mode::name),
            "tip": tip,
            "green": green,
            "green_full": green_full,
            "unverified": unverified,
            "unfull": unfull,
            "rounds": self.ext.verify.rounds.load(std::sync::atomic::Ordering::SeqCst),
            "full_queued": self.ext.verify.full_wanted.load(std::sync::atomic::Ordering::SeqCst),
            "green_rule": rules.green.name(),
            "rules_pending": rules != asked,
            "blocked": st.blocked,
            "accepted": st.accepted.last(),
            "green_tested": st.tested().map(marker),
            "running": running.map(|r| json!({"phase": r.phase, "tip": r.tip, "since_ms": r.since_ms, "runs": r.runs})),
            "last_run": st.last_run,
            "breakdown": st.breakdown,
            "incident": st.incident.as_ref().map(state::incident_json),
            "held": self.held_view(&st),
            "inconclusive": st.inconclusive,
            "reverts": reverts,
            "flaky": st.flaky.iter().rev().take(PANEL_REVERTS).collect::<Vec<_>>(),
            "history": st.history.iter().rev().take(PANEL_REVERTS).collect::<Vec<_>>(),
            "test_history": st
                .test_history
                .iter()
                .filter(|(_, r)| r.flaky_passes > 0 || r.consecutive > 0)
                .take(PANEL_REVERTS)
                .map(|(t, r)| json!({
                    "test": t, "fails": r.fails, "flaky_passes": r.flaky_passes,
                    "consecutive": r.consecutive, "last_ms": r.last_ms,
                    "unstable": r.flaky_passes > 0,
                }))
                .collect::<Vec<_>>(),
            "suppressed": st.suppressed.iter().rev().take(PANEL_REVERTS).collect::<Vec<_>>(),
            "repairs": self.ext.hooks.verify.repairs(self),
            "stats": st.stats,
        }))
    }

    /// Writes `verify/panel.json` (atomic, not durable); a failure only means a stale panel.
    pub(crate) fn write_panel(&self) {
        if let Ok(panel) = self.panel() {
            let _ = state::write_json(self.store.dir(), "panel.json", &panel, false);
        }
    }

    /// Whether the project has its changes tested: it asked for verification, has a command and
    /// something (this server or a connected runner) can run it. When it does is the project's mode.
    pub(crate) fn will_verify(&self) -> bool {
        self.cfg_cached().is_ok_and(|cfg| {
            cfg.verify.declared() && cfg.verify_resolved().is_some() && self.can_verify(&cfg)
        })
    }

    /// The trunk's health as the commands show it (`None` when the project does not verify).
    pub(crate) fn trunk_view(&self, agent: Option<&str>) -> Option<Value> {
        // A replica's trunk is judged in its server: nothing here to say about it.
        if self.ext.hooks.upstream.written_elsewhere(self) {
            return None;
        }
        let cfg = self.cfg_cached().ok()?;
        let st = self.vstate(Clone::clone);
        if !cfg.verify.enabled()
            && st.green.is_none()
            && st.incident.is_none()
            && st.blocked.is_none()
        {
            return None;
        }
        let tip = self.store.tip().0;
        let running = lock(&self.ext.verify.running).is_some();
        let responsible = st
            .incident
            .as_ref()
            .is_some_and(|i| agent.is_some_and(|a| a == i.responsible.agent));
        Some(json!({
            "tip": tip,
            "mode": cfg.verify.mode_resolved().map_or("off", Mode::name),
            "green": st.green.as_ref().map(|g| g.tx),
            "green_scope": st.green.as_ref().map(|g| g.scope.clone()),
            "green_kind": st.green.as_ref().map(|g| g.kind.clone()),
            "green_not_run": st.green.as_ref().map(|g| g.not_run.clone()),
            "blocked": st.blocked,
            "unverified_accepted": self.unverified_acceptances(),
            "unverified": st.green.as_ref().map_or(tip, |g| tip.saturating_sub(g.tx)),
            "green_full": st.green_full.as_ref().map(|g| g.tx),
            "unfull": st.green_full.as_ref().map_or(tip, |g| tip.saturating_sub(g.tx)),
            "verifying": running,
            "incident": st.incident.as_ref().map(state::incident_json),
            "you_are_responsible": responsible,
            "held": self.held_view(&st),
        }))
    }

    // lang:begin
    /// Closes the open incident `id` by hand (`jig verify --dismiss <n> "reason"`, contract F9 §2.3): it
    /// is kept in the history with who closed it and why, and in the activity log. `@verde` does not move.
    pub(crate) fn dismiss_incident(
        &self,
        id: u64,
        agent: &str,
        person: Option<&str>,
        reason: &str,
    ) -> Result<Value> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(
                JigError::invalid(tr!(es: "falta el motivo: jig verify --dismiss <n> \"motivo\"", en: "the reason is missing: jig verify --dismiss <n> \"reason\""))
                    .with_next(tr!(es: "jig verify --dismiss <n> \"motivo\"", en: "jig verify --dismiss <n> \"reason\"")),
            );
        }
        let open = self.vstate(|s| s.incident.as_ref().map(|i| i.id));
        if open != Some(id) {
            let msg = match open {
                Some(o) => {
                    tr!(es: "el incidente abierto es el #{o}, no el #{id}", en: "the open incident is #{o}, not #{id}")
                }
                None => {
                    tr!(es: "no hay ningún incidente abierto (el #{id} ya está cerrado o no existe)", en: "there is no open incident (#{id} is already closed or does not exist)")
                }
            };
            return Err(JigError::not_found(msg));
        }
        let now = now_ms();
        let mut closed = None;
        self.update_state(|s| {
            if let Some(inc) = s.incident.take() {
                s.stats.ms_broken_total += now.saturating_sub(inc.broken_since_ms);
                let dismissal = Dismissal {
                    agent: agent.to_string(),
                    person: person.map(str::to_string),
                    human_verified: person.is_some(),
                    reason: clip(reason, 500),
                };
                let done = ClosedIncident::of(inc, now, 0, false, Some(dismissal));
                closed = Some(done.clone());
                s.history.push(done);
                let excess = s.history.len().saturating_sub(state::HISTORY_KEEP);
                s.history.drain(..excess);
            }
        })?;
        self.vevent(json!({
            "phase": "incident_dismissed", "incident": id, "agent": agent, "reason": clip(reason, 500),
            "person": person, "human_verified": person.is_some(),
            "record": closed,
        }));
        self.write_panel();
        Ok(json!({"dismissed": id, "reason": clip(reason, 500), "agent": agent}))
    }

    /// The phases of the verifier that clients of the event diary care about.
    fn publish_verify_event(&self, e: &Value) {
        // Every way a run ends is one kind of event: `tx` is the change verified, `ok` is null for
        // a cancelled run, which judged nothing.
        let finished = |result: &str, ok: Option<bool>| {
            let ms = e["ms"].as_u64().unwrap_or_else(|| self.run_ms());
            json!({"ok": ok, "result": result, "tx": e["tip"], "tip": e["tip"], "scope": e["scope"],
                "duration_ms": ms})
        };
        let (kind, data) = match e["phase"].as_str().unwrap_or("") {
            "start" => ("verify_started", json!({"tip": e["tip"]})),
            "green" => {
                let mut data = finished("pass", Some(true));
                for key in ["kind", "not_run", "previous_rules"] {
                    data[key] = e[key].clone();
                }
                ("verify_finished", data)
            }
            "fail" => ("verify_finished", finished("fail", Some(false))),
            "cancelled" => ("verify_finished", finished("cancel", None)),
            "incident" => (
                "incident_opened",
                json!({"incident": e["incident"], "tip": e["tip"], "responsible": e["responsible"]}),
            ),
            "incident_closed" => (
                "incident_closed",
                closed_event(e, "closed_by", &e["closed_by"]),
            ),
            "incident_dismissed" => (
                "incident_closed",
                closed_event(e, "dismissed_by", &e["agent"]),
            ),
            "revert_held" => (
                "revert_held",
                json!({"tx": e["of"], "tip": e["tip"], "tests": e["tests"], "said": e["said"],
                    "ways_out": tr!(es: "jig revert @{}, o entra un arreglo", en: "jig revert @{}, or land a fix", e["of"])}),
            ),
            "hold_cleared" => ("hold_closed", json!({"tx": e["of"], "cleared_by": e["by"]})),
            "hold_dismissed" => (
                "hold_closed",
                json!({"tx": e["of"], "dismissed_by": e["agent"], "reason": e["reason"],
                    "person": e["person"], "human_verified": e["human_verified"]}),
            ),
            "revert_manual" if !e["revert_tx"].is_null() => (
                "tx_reverted",
                json!({"tx": e["of"], "revert_tx": e["revert_tx"], "person": e["person"],
                    "human_verified": e["human_verified"]}),
            ),
            "revert" => (
                "tx_reverted",
                json!({"tx": e["of"], "revert_tx": e["revert_tx"], "tip": e["tip"], "incident_id": e["incident_id"]}),
            ),
            _ => return,
        };
        self.emit(kind, data);
    }
    // lang:end

    /// Records an event in the activity log.
    pub(super) fn vevent(&self, mut event: Value) {
        event["event"] = json!("verify");
        event["project"] = json!(self.name);
        self.publish_verify_event(&event);
        self.ext.event(event);
    }

    // ---- the folder ----

    /// The path of the verifier folder.
    pub(crate) fn verify_dir(&self) -> PathBuf {
        self.scratch_root().join(VERIFY_DIR)
    }

    /// One session in the verifier folder: bring it to `plan.tree`, regenerate, and run what the plan says.
    fn exec_in_verify(&self, cfg: &ProjectConfig, plan: ExecPlan<'_>) -> Result<Executed> {
        self.cancel_point()?;
        let done = self.exec_uncancelled(cfg, plan);
        // Whatever a killed command said (a failure, an error) counts for nothing.
        self.cancel_point()?;
        done
    }

    /// `Err` once the round in progress was cancelled: the error climbs out of the round, so nothing
    /// more is run, recorded, blamed or reverted.
    fn cancel_point(&self) -> Result<()> {
        // A change that entered before the run was marked as one to take over from.
        self.preempt_idle_full();
        if !self
            .ext
            .verify
            .cancel
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(());
        }
        Err(cancelled_error())
    }

    /// `jig verify --cancel`: asks the round in progress (battery, repeat, culprit search or
    /// reversion) to stop; the process group of its command is killed.
    pub(crate) fn cancel_run(&self) -> Result<Value> {
        let running = lock(&self.ext.verify.running);
        let Some(r) = running.as_ref() else {
            return Ok(json!({"cancelled": false, "tip": self.store.tip().0}));
        };
        self.ext
            .verify
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(json!({"cancelled": true, "phase": r.phase, "tip": r.tip, "runs": r.runs}))
    }

    fn exec_uncancelled(&self, cfg: &ProjectConfig, plan: ExecPlan<'_>) -> Result<Executed> {
        // Set again by the runner that ends the job; otherwise it is this server's.
        *lock(&self.ext.verify.ran_by) = None;
        // A connected runner takes the job; the embedded one only when there is none. A reversion that
        // regenerates files stays embedded.
        if plan.regen.is_empty()
            && let Some(done) = self.exec_remote(cfg, plan.tree, &plan.what, &[], None)?
        {
            return Ok(done);
        }
        self.exec_embedded(cfg, plan)
    }

    // lang:begin
    /// Runs `plan` in the server itself.
    fn exec_embedded(&self, cfg: &ProjectConfig, plan: ExecPlan<'_>) -> Result<Executed> {
        // A reversion that regenerates cannot go to a runner yet, and a host only server cannot do it.
        if !plan.regen.is_empty() {
            self.exec_permit()?;
        }
        if !self.embedded_may_run(cfg) {
            let mut why = tr!(es: "sin probar: no hay ningún runner conectado para este proyecto", en: "not tested: there is no runner connected for this project");
            if let Some(hint) = self.no_group() {
                why = format!("{why}. {hint}");
            }
            return Err(
                JigError::new(ErrorCode::Busy, why).with_details(json!({"reason": "no_runner"}))
            );
        }
        self.ext.hooks.executor.verify(self, cfg, plan)
    }
    // lang:end

    /// What to do about a project of no group; `None` when it has one.
    fn no_group(&self) -> Option<String> {
        matches!(crate::project::group_of(self.store.root_dir()), Ok(None))
            .then(|| crate::organization::no_group_hint(self.base_name()))
    }

    /// Whether the labels this machine has satisfy `[verify] runs_on`.
    fn embedded_may_run(&self, cfg: &ProjectConfig) -> bool {
        self.runs_commands() && labels_cover(&own_labels(), cfg.verify.runs_on())
    }

    /// Whether something could run this project's verification now: this server or a connected runner.
    pub(crate) fn can_verify(&self, cfg: &ProjectConfig) -> bool {
        self.embedded_may_run(cfg) || self.remote_ready(cfg)
    }

    /// Whether a run is queued for a runner and none has taken it.
    pub(crate) fn job_unclaimed(&self) -> bool {
        self.ext.runners.get().is_some_and(|q| {
            let jobs = q.jobs(self.base_name(), self.trunk(), now_ms());
            !jobs.is_empty() && jobs.iter().all(|j| j.state != "claimed")
        })
    }

    /// Whether a connected runner could take this project's verification.
    fn remote_ready(&self, cfg: &ProjectConfig) -> bool {
        self.ext.runners.get().is_some_and(|q| {
            let mut need = cfg.verify.runs_on().to_vec();
            let rules = self.effective_rules(&cfg.rules());
            if !rules.groups.is_empty() && rules.green != GreenLevel::Check {
                need.push(GROUPS_LABEL.to_string());
            }
            q.ready(self.base_name(), &need, now_ms())
        })
    }

    /// Queues the job for a runner and waits for its result; `None` when no connected runner can take it
    /// (there was none, or it went away and nobody is left).
    fn exec_remote(
        &self,
        cfg: &ProjectConfig,
        tree: &Manifest,
        what: &What<'_>,
        excluded: &[String],
        limit: Option<Duration>,
    ) -> Result<Option<Executed>> {
        let Some(queue) = self.ext.runners.get() else {
            return Ok(None);
        };
        let (task, given) = what.task(cfg);
        // A runner that does not know test groups is never handed a job with them.
        let runs_on = required_labels(&task, cfg.verify.runs_on());
        if !queue.ready_excluding(self.base_name(), &runs_on, excluded, now_ms()) {
            return Ok(None);
        }
        let hash = self.store.put_manifest(tree)?;
        self.store.sync_blobs()?;
        // What this job runs is what `jigd` says now, whatever its result says later.
        let handed = task.clone();
        let job = NewJob {
            spec: JobSpec {
                job_id: String::new(),
                project: self.base_name().to_string(),
                // Said when a runner takes the job: they may change while it waits.
                project_id: String::new(),
                group_generation: 0,
                trunk: self.trunk().to_string(),
                tx: self.store.tip().0,
                manifest: hash.to_hex(),
                task,
                env: vec![
                    ("JIG_PROJECT".into(), self.base_name().to_string()),
                    ("JIG_FOLDER".into(), VERIFY_ID.into()),
                    ("JIG_SLOT".into(), VERIFY_SLOT.to_string()),
                    (
                        "JIG_PORT_BASE".into(),
                        cfg.port_base(VERIFY_SLOT).to_string(),
                    ),
                    ("GOFLAGS".into(), "-trimpath".into()),
                ],
                env_passthrough: cfg.commands.env_passthrough.clone(),
                isolated_home: cfg.commands.isolated_home == Some(true),
            },
            tree: Arc::new(tree.clone()),
            runs_on,
            level: if given == "full" { "full" } else { "fast" }.to_string(),
            queued_ms: now_ms(),
            // A confirmation holds a reversion and gives up in a while: it goes first. Then the trunks
            // in the order of their turns.
            rank: match limit {
                Some(_) => 0,
                None => 1 + crate::trunks::rank_of(self.trunk()),
            },
        };
        let id = queue.submit_excluding(job, excluded.to_vec());
        let tx = self.store.tip().0;
        let level = if given == "full" { "full" } else { "fast" };
        self.emit(
            "verify_queued",
            json!({"job_id": id, "tx": tx, "level": level}),
        );
        let mut announced = false;
        let none = |scope, output: &str| Executed {
            regenerated: Vec::new(),
            run: Some(CommandOutcome {
                exit_code: -1,
                output: output.to_string(),
                duration_ms: 0,
                timed_out: false,
            }),
            command: String::new(),
            ran_as: String::new(),
            scope,
            fallback: None,
            selected: Vec::new(),
            env: String::new(),
            by: None,
        };
        // Only the runner's machine is busy while this waits: other projects queue theirs meanwhile.
        let _other_trunks_go_on = crate::trunks::HeavyTurn::pause();
        let submitted = Instant::now();
        loop {
            if let Err(cancelled) = self.cancel_point() {
                queue.remove(&id);
                return Err(cancelled);
            }
            let step = queue.step(&id, now_ms());
            // A confirmation does not wait for ever: nobody taking it, or no answer, confirms nothing.
            if let Some(limit) = limit {
                let waited = submitted.elapsed();
                let unclaimed =
                    matches!(step, Step::Waiting { .. }) && waited >= limit.min(CLAIM_WAIT);
                let unanswered =
                    step == Step::Running && waited >= limit.min(CLAIM_WAIT) + limit + ANSWER_GRACE;
                if unclaimed || unanswered {
                    queue.remove(&id);
                    return Ok(None);
                }
            }
            match step {
                Step::Done(done) => {
                    let by = queue.take_run_by(&id);
                    let runner = by.as_ref().map(|b| b.reference.clone());
                    if let Some(id) = &runner {
                        lock(&self.ext.verify.reporters).insert(id.clone());
                    }
                    *lock(&self.ext.verify.ran_by) = by.map(|by| json!(by));
                    self.note_said(runner.as_deref(), tree, done.ran, done.exit_code);
                    let Some(own) = remote_result::accept(&handed, given, &done) else {
                        self.vevent(json!({"phase": "runner_result_refused", "job_id": id}));
                        return Ok(Some(none(
                            given,
                            "el resultado del runner no corresponde al trabajo",
                        )));
                    };
                    if own.differs {
                        self.vevent(json!({"phase": "runner_mismatch", "job_id": id}));
                    }
                    let run = done.ran.then(|| CommandOutcome {
                        exit_code: done.exit_code,
                        output: done.output.clone(),
                        duration_ms: done.duration_ms,
                        timed_out: done.timed_out,
                    });
                    return Ok(Some(Executed {
                        regenerated: Vec::new(),
                        run,
                        command: own.command,
                        ran_as: own.ran_as,
                        scope: own.scope,
                        fallback: done.fallback.clone(),
                        selected: done.selected.clone(),
                        env: own.env,
                        by: runner,
                    }));
                }
                // No result: it says nothing about the code.
                Step::Lost => return Ok(Some(none(given, "el runner se perdió varias veces"))),
                // Alive but never finishing: the job goes to another runner (or to this server).
                Step::Running
                    if limit.is_none()
                        && let Some((runner, wait)) =
                            queue.take_back_overdue(&id, handed.limit_ms(), now_ms()) =>
                {
                    announced = false;
                    self.vevent(json!({
                        "phase": "runner_timeout", "job_id": id, "tx": tx,
                        "runner": key_id(&runner),
                        "cooldown_s": wait / 1000,
                    }));
                }
                step @ (Step::Running | Step::Waiting { ready: true }) => {
                    if step == Step::Running && !announced {
                        let held = queue.jobs(self.base_name(), self.trunk(), now_ms());
                        if let Some(job) = held.iter().find(|j| j.job_id == id) {
                            announced = true;
                            self.emit(
                                "verify_claimed",
                                json!({"job_id": id, "tx": job.tx, "runner": job.runner}),
                            );
                        }
                    }
                    queue.wait(Duration::from_millis(500))
                }
                Step::Waiting { ready: false } | Step::Unknown => {
                    queue.remove(&id);
                    return Ok(None);
                }
            }
        }
    }

    /// Keeps who ran what, for a held revert, and that this trunk has taken a runner's word.
    fn note_said(&self, runner: Option<&str>, tree: &Manifest, ran: bool, exit_code: i32) {
        let dir = state::dir(self.store.dir());
        let _ = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(dir.join("runner-used"), ""));
        let hash = self.store.put_manifest(tree).map(|h| h.to_hex());
        let what = match (ran, exit_code) {
            (false, _) => "no corrió nada".to_string(),
            (true, 0) => "pasa".to_string(),
            (true, code) => format!("falla (código {code})"),
        };
        let mut said = lock(&self.ext.verify.said);
        if said.len() < TESTS_KEEP {
            said.push(format!(
                "{}: árbol {} {what}",
                runner.map_or("un runner", key_id),
                hash.as_deref().map_or("?", |h| h.get(..12).unwrap_or(h)),
            ));
        }
    }

    /// Whether any evidence of this trunk may be a runner's word (its results, or receipts they left).
    fn took_a_runners_word(&self) -> bool {
        let dir = state::dir(self.store.dir());
        dir.join("runner-used").exists() || dir.join("runner-results.jsonl").exists()
    }

    /// Before a revert: once a runner's word is among the evidence, the tree with the change has to fail
    /// and the tree without it has to pass for the server itself, when it may run, or else for two
    /// different runners. `Some(who said what)` when nobody confirms it.
    fn unconfirmed(
        &self,
        cfg: &Arc<ProjectConfig>,
        r: &Reverting<'_>,
        with: &Manifest,
        without: &Manifest,
    ) -> Result<Option<Doubt>> {
        if !self.took_a_runners_word() {
            return Ok(None);
        }
        let Some(v) = self.resolved(cfg) else {
            return Ok(None);
        };
        let zones = cfg.zone_list().unwrap_or_default();
        let env = zone_exports(&zones, &changed_lines(r.before, r.after), false);
        let line = crate::affected::with_env(&env, &v.whole());
        let what = || What::Command {
            command: &line,
            timeout: v.timeout,
            scope: "full",
        };
        let format = v.format.as_ref();
        for (tree, broken) in [(with, true), (without, false)] {
            let mut asked: Vec<String> = Vec::new();
            let executors = if self.embedded_may_run(cfg) { 1 } else { 2 };
            for _ in 0..executors {
                self.cancel_point()?;
                let done = if self.embedded_may_run(cfg) {
                    let plan = ExecPlan {
                        tree,
                        regen: &[],
                        what: what(),
                    };
                    Some(self.exec_embedded(cfg, plan)?)
                } else {
                    self.exec_remote(cfg, tree, &what(), &asked, Some(v.timeout))?
                };
                self.cancel_point()?;
                let side = if broken { "con" } else { "sin" };
                let Some((out, by)) = done.and_then(|d| Some((d.run?, d.by))) else {
                    let mut said = lock(&self.ext.verify.said).clone();
                    said.push(format!(
                        "nadie más puede confirmar el árbol {side} el cambio"
                    ));
                    // Nobody vetoed: whoever accused cannot clear it on its own either.
                    let accusers: Vec<String> =
                        lock(&self.ext.verify.reporters).iter().cloned().collect();
                    let queue = self.ext.runners.get();
                    if queue.is_some_and(|q| {
                        q.kept_apart_by_organisation(self.base_name(), &accusers, now_ms())
                    }) {
                        said.push(SAME_RESPONSIBLE.to_string());
                    }
                    return Ok(Some(Doubt {
                        said,
                        barred: accusers,
                    }));
                };
                let agrees = !no_signal(&out)
                    && if broken {
                        remote_result::agrees_broken(format, r.tests, &out)
                    } else {
                        remote_result::agrees_fixed(format, r.tests, r.output, &out)
                    };
                if !agrees {
                    let mut said = lock(&self.ext.verify.said).clone();
                    said.push(format!(
                        "{}{NOT_CONFIRMED}el árbol {side} el cambio {}",
                        by.as_deref().map_or("el servidor", key_id),
                        if out.success() { "pasa" } else { "falla" },
                    ));
                    return Ok(Some(Doubt {
                        said,
                        barred: by.into_iter().collect(),
                    }));
                }
                asked.extend(by);
            }
        }
        Ok(None)
    }

    /// Records a change under suspicion and tells: nothing is reverted and the trunk goes on.
    fn hold(&self, r: &Reverting<'_>, tip: u64, doubt: Doubt) -> Result<()> {
        let barred = match self.ext.runners.get() {
            Some(q) => q.named(&doubt.barred),
            None => Vec::new(),
        };
        let mut held = state::Held {
            tx: r.culprit.id.0,
            tip,
            agent: r.culprit.author.agent.clone(),
            tests: r.tests.iter().take(TESTS_KEEP).cloned().collect(),
            said: doubt.said,
            barred,
            time_ms: now_ms(),
        };
        self.update_state(|s| {
            // Blamed again: what barred it before still does.
            for old in s.held.iter().filter(|h| h.tx == held.tx) {
                for b in &old.barred {
                    if !held.barred.contains(b) {
                        held.barred.push(b.clone());
                    }
                }
            }
            s.held.retain(|h| h.tx != held.tx);
            s.held.push(held.clone());
            let excess = s.held.len().saturating_sub(state::HISTORY_KEEP);
            s.held.drain(..excess);
        })?;
        self.vevent(json!({
            "phase": "revert_held", "of": held.tx, "tip": tip, "agent": held.agent,
            "tests": held.tests, "said": held.said,
        }));
        self.verify_notify();
        Ok(())
    }

    /// A culprit that changed nothing but `jig.toml` is not undone by the server: a person decides.
    fn hold_rules_change(
        &self,
        culprit: &TxRecord,
        tip: u64,
        tests: &[String],
        output: &str,
    ) -> Result<()> {
        let nothing = Manifest::default();
        self.hold(
            &Reverting {
                culprit,
                before: &nothing,
                after: &nothing,
                tested: None,
                tests,
                output,
                runs: 0,
                search_runs: 0,
                detected_ms: now_ms(),
            },
            tip,
            Doubt {
                said: vec![CONFIG_ONLY.to_string()],
                barred: Vec::new(),
            },
        )
    }

    /// The whole battery passed on the tip, run by `by` (`None`: this server): the suspicions that
    /// executor may clear are gone.
    fn release_holds(&self, by: Option<&str>, tip: u64) -> Result<()> {
        let who = by.and_then(|id| {
            let named = self.ext.runners.get()?.named(&[id.to_string()]);
            named.into_iter().next()?.who
        });
        let clears = |h: &state::Held| {
            by.is_none_or(|id| h.barred.iter().all(|b| b.other_than(id, who.as_ref())))
        };
        // A pass says nothing of a change that was not in the tree: its suspicion stays for when it
        // comes back.
        let held = self.vstate(|s| s.held.clone());
        let open = self.open_holds(&held);
        let cleared: Vec<u64> = open.iter().filter(|h| clears(h)).map(|h| h.tx).collect();
        if cleared.is_empty() {
            return Ok(());
        }
        self.update_state(|s| s.held.retain(|h| !cleared.contains(&h.tx)))?;
        for of in cleared {
            self.vevent(json!({
                "phase": "hold_cleared", "of": of, "tip": tip,
                "by": by.map_or("el servidor", key_id),
            }));
        }
        Ok(())
    }

    // lang:begin
    /// A person closes the suspicion on `@tx` without reverting (`jig verify --dismiss-held <n> "reason"`).
    pub(crate) fn dismiss_hold(
        &self,
        tx: u64,
        agent: &str,
        person: Option<&str>,
        reason: &str,
    ) -> Result<Value> {
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(JigError::invalid(
                tr!(es: "falta el motivo para cerrar la sospecha", en: "the reason to close the suspicion is missing"),
            ));
        }
        let Some(held) = self.vstate(|s| s.held.iter().find(|h| h.tx == tx).cloned()) else {
            return Err(JigError::not_found(
                tr!(es: "no hay ninguna sospecha abierta sobre @{tx}", en: "there is no open suspicion about @{tx}"),
            ));
        };
        self.update_state(|s| s.held.retain(|h| h.tx != tx))?;
        self.vevent(json!({
            "phase": "hold_dismissed", "of": tx, "agent": agent, "reason": clip(reason, 500),
            "person": person, "human_verified": person.is_some(), "said": held.said,
        }));
        self.write_panel();
        Ok(json!({"dismissed_held": tx, "human_verified": person.is_some()}))
    }
    // lang:end

    /// The open suspicions as they are shown: `still_red` while no green reaches the change, so
    /// whatever lands after it is tested with its breakage inside.
    pub(crate) fn held_view(&self, st: &state::State) -> Vec<Value> {
        let green = st.green.as_ref().map(|g| g.tx);
        self.open_holds(&st.held)
            .iter()
            .map(|h| {
                let mut h = h.clone();
                for named in &mut h.barred {
                    named.id = key_id(&named.id).to_string();
                }
                let mut v = json!(h);
                v["said_code"] = said_codes(&h.said);
                let since = self.back_since(h.tx);
                v["still_red"] = json!(green.is_none_or(|g| since.is_some_and(|s| g < s)));
                v["green"] = json!(green);
                // Listed although reverted: a later change brought some of it back.
                let undone = self.reverts_in_force().unwrap_or_default();
                if let Some((revert, _)) = undone.iter().find(|(_, of)| *of == h.tx) {
                    v["reverted_by"] = json!(revert);
                    v["back_by"] = json!(since);
                    v["back_paths"] = json!(self.back_paths(h.tx));
                }
                v
            })
            .collect()
    }

    /// A revert someone asked for (`revert`): kept in the log with who decided it. The suspicion on
    /// `@of` is not shown while the revert is in force, and comes back if the revert is reverted.
    pub(crate) fn note_manual_revert(
        &self,
        of: u64,
        revert_tx: Option<u64>,
        agent: &str,
        person: Option<&str>,
        reason: &str,
    ) {
        let held = revert_tx.is_some() && self.vstate(|s| s.held.iter().any(|h| h.tx == of));
        self.vevent(json!({
            "phase": "revert_manual", "of": of, "revert_tx": revert_tx, "agent": agent,
            "reason": clip(reason, 500), "person": person, "human_verified": person.is_some(),
            "held": held,
        }));
        self.write_panel();
    }

    /// The first paths `@tx` changed that are at the tip as it left them.
    fn back_paths(&self, tx: u64) -> Vec<String> {
        let paths = || -> Result<Vec<String>> {
            let before = self.store.manifest(TxId(tx.saturating_sub(1)))?;
            let after = self.store.manifest(TxId(tx))?;
            let tip = self.store.manifest(self.store.tip())?;
            let changed: BTreeSet<_> = after
                .entries
                .keys()
                .chain(before.entries.keys())
                .filter(|p| before.entries.get(*p) != after.entries.get(*p))
                .collect();
            Ok(changed
                .into_iter()
                .filter(|p| tip.entries.get(*p) == after.entries.get(*p))
                .take(5)
                .map(|p| p.as_str().to_string())
                .collect())
        };
        paths().unwrap_or_default()
    }

    /// Since which change what `@tx` did is in the trunk: `@tx` (or the revert of its revert) while
    /// no revert of it is in force, or else the first later change that brought some of it back.
    fn back_since(&self, tx: u64) -> Option<u64> {
        let undone = self.reverts_in_force().unwrap_or_default();
        let Some((revert, _)) = undone.iter().find(|(_, of)| *of == tx) else {
            return Some(self.restored_at(tx));
        };
        let brought = || -> Result<Option<u64>> {
            let before = self.store.manifest(TxId(tx.saturating_sub(1)))?;
            let after = self.store.manifest(TxId(tx))?;
            let changed: Vec<_> = after
                .entries
                .keys()
                .chain(before.entries.keys())
                .filter(|p| before.entries.get(*p) != after.entries.get(*p))
                .collect();
            let tip = self.store.tip().0;
            let has = |at: u64| -> Result<bool> {
                let tree = self.store.manifest(TxId(at))?;
                Ok(changed
                    .iter()
                    .any(|p| tree.entries.get(*p) == after.entries.get(*p)))
            };
            if !has(tip)? {
                return Ok(None);
            }
            for later in revert + 1..tip {
                if has(later)? {
                    return Ok(Some(later));
                }
            }
            Ok(Some(tip))
        };
        brought().unwrap_or_default()
    }

    /// The suspicions on changes whose content is in the trunk, however it came to be there.
    pub(crate) fn open_holds(&self, held: &[state::Held]) -> Vec<state::Held> {
        held.iter()
            .filter(|h| self.back_since(h.tx).is_some())
            .cloned()
            .collect()
    }

    /// Stores the receipt of a run and counts it; returns the receipt's file name and the failing tests.
    /// Adds a run to the breakdown `jig verify` shows.
    fn note_step(&self, why: &str, scope: &str, out: &CommandOutcome) {
        let mut runs = lock(&self.ext.verify.breakdown);
        if runs.len() < 100 {
            runs.push(
                json!({"why": why, "scope": scope, "ok": out.success(), "ms": out.duration_ms}),
            );
        }
    }

    fn record_run(
        &self,
        manifest: &Hash,
        command: &str,
        scope: &str,
        out: &CommandOutcome,
        tip: u64,
        search: bool,
    ) -> Result<(String, Vec<String>)> {
        let tests = if out.success() {
            Vec::new()
        } else {
            failing_tests(&out.output)
        };
        let runner = lock(&self.ext.verify.ran_by)
            .take()
            .unwrap_or_else(super::provenance::local);
        let name = receipts::store_run(
            &self.receipts(),
            &RunReceipt {
                manifest,
                command,
                exit_code: out.exit_code,
                duration_ms: out.duration_ms,
                timed_out: out.timed_out,
                scope,
                tests_failed: &tests,
                runner: &runner,
            },
        )?;
        let (ok, ms) = (out.success(), out.duration_ms);
        if !search {
            let finished = now_ms();
            self.note_run(&super::runs::RunNote {
                scope,
                tip,
                started_ms: finished.saturating_sub(ms),
                finished_ms: finished,
                ok,
                receipt: Some(name.as_str()),
                output: (!ok).then_some(out.output.as_str()),
                failing: &tests,
                runner: runner.clone(),
            });
        }
        let scope_narrow = scope == "narrow";
        self.update_state(|s| {
            s.stats.runs += 1;
            if scope_narrow {
                s.stats.narrow_runs += 1;
            }
            if search {
                s.stats.search_runs += 1;
            } else {
                s.last_run = Some(LastRun {
                    runner: runner.clone(),
                    tip,
                    scope: scope.to_string(),
                    ok,
                    duration_ms: ms,
                    time_ms: now_ms(),
                });
            }
        })?;
        Ok((name, tests))
    }

    // ---- the task ----

    /// A change was approved and may not have entered: look again in a while.
    pub(crate) fn approvals_retry_later(&self) {
        if let Some(task) = self.ext.verify.approvals.get() {
            task.wake_in(APPROVALS_RETRY);
        }
    }

    /// One retry of the approved changes, and whether another is needed.
    fn approvals_step(&self) -> Next {
        if self.is_retired() {
            // Its folder may still be being moved or removed.
            return if self.store.dir().exists() {
                Next::After(APPROVALS_RETRY)
            } else {
                Next::Done
            };
        }
        self.redrive_approved();
        if self.has_approved_waiting() {
            Next::After(APPROVALS_RETRY)
        } else {
            Next::Sleep
        }
    }

    // lang:begin
    /// One look of the verifier, and when it wants the next.
    fn verifier_step(&self) -> Next {
        let wait = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // One verifier looks at a tip at a time across the trunks of the machine (P1).
            // The tick first: a round gives its turn away while it waits for a runner.
            let _tick = lock(&self.tick);
            let _turn = crate::trunks::HeavyTurn::wait(crate::trunks::rank_of(self.trunk()));
            if self.is_retired() {
                return Ok(Duration::ZERO);
            }
            self.verify_tick()
        }))
                .unwrap_or_else(|_| Err(JigError::internal(tr!(es: "el verificador entró en pánico", en: "the verifier panicked"))))
                .inspect(|_| {
                    self.ext
                        .verify
                        .errors
                        .store(0, std::sync::atomic::Ordering::SeqCst);
                })
                .unwrap_or_else(|e| {
                    // Consecutive errors wait longer each time, up to a cap: a full disk or an
                    // unreadable record never turns into a loop of whole batteries (review RB10).
                    let errors = self
                        .ext
                        .verify
                        .errors
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        + 1;
                    let wait = error_wait(errors);
                    let said = json!({"phase": "error", "code": e.code, "message": clip(&e.message, 300), "errors": errors, "retry_in_s": wait.as_secs()});
                    self.vevent(crate::server::kept_error(said, &e));
                    self.clear_running();
                    wait
                });
        // `project_delete` holds `tick` while it decides, so a set flag seen here is final.
        if self.is_retired() {
            if !self.store.dir().exists() {
                return Next::Done;
            }
            // Its folder is still being moved or removed: the only worker is not held on it.
            return Next::After(wait.max(Duration::from_millis(100)));
        }
        // The sweeps of all trunks happen together: one wake-up for any number of them.
        if wait == SWEEP {
            Next::Within(SWEEP)
        } else {
            Next::After(wait)
        }
    }
    // lang:end

    /// Drops a green that the log does not support (never happens unless the log is damaged).
    fn reconcile(&self) {
        let green = self.vstate(|s| s.green.clone());
        if let Some(g) = green {
            let ok = self
                .store
                .record_head(TxId(g.tx))
                .is_ok_and(|r| r.manifest == g.manifest);
            if !ok {
                let _ = self.update_state(|s| s.green = None);
            }
        }
        let tested = self.vstate(|s| s.green_tested.clone());
        if let Some(g) = tested
            && !self
                .store
                .record_head(TxId(g.tx))
                .is_ok_and(|r| r.manifest == g.manifest)
        {
            let _ = self.update_state(|s| s.green_tested = None);
        }
        let full = self.vstate(|s| s.green_full.clone());
        if let Some(g) = full {
            let ok = self
                .store
                .record_head(TxId(g.tx))
                .is_ok_and(|r| r.manifest == g.manifest);
            if !ok {
                let _ = self.update_state(|s| s.green_full = None);
            }
        }
        self.write_panel();
    }

    /// One look at the tip; returns how long to wait before the next one.
    fn verify_tick(&self) -> Result<Duration> {
        let rt = &self.ext.verify;
        let tip = self.store.tip().0;
        let cfg = self.cfg_cached()?;
        let Some(v) = self.resolved(&cfg) else {
            if self.effective_rules(&cfg.rules()).mode.is_some()
                && self.vstate(|s| s.rules.is_some() || s.green.is_some())
            {
                self.block(
                    tip,
                    format!(
                        "no hay batería que correr (ni [verify] command ni [commands] test) y las reglas en vigor piden más que compilar: no hay verde ({})",
                        super::green::accept_command(self.vstate(|s| s.rules_change).unwrap_or(tip))
                    ),
                )?;
            }
            return Ok(SWEEP);
        };
        let forced = rt.take_forced();
        if forced {
            *lock(&rt.hold) = None;
        } else if v.mode != Mode::Manual {
            let mut hold = lock(&rt.hold);
            if let Some(at) = *hold {
                let still = at == tip
                    && (v.mode != Mode::Idle
                        || machine_quiet(
                            self.batcher.busy(),
                            jig_fs::load_averages(),
                            v.idle_load_below,
                        ));
                if still {
                    return Ok(if v.mode == Mode::Idle {
                        IDLE_POLL
                    } else {
                        v.poll
                    });
                }
                *hold = None;
            }
        }
        match v.mode {
            Mode::Manual if !forced => return Ok(SWEEP),
            Mode::Idle
                if !forced
                    && !self.remote_ready(&cfg)
                    && !machine_quiet(
                        self.batcher.busy(),
                        jig_fs::load_averages(),
                        v.idle_load_below,
                    ) =>
            {
                return Ok(IDLE_POLL);
            }
            Mode::Idle if !forced && !self.remote_ready(&cfg) && self.busy_by_project(&v) => {
                return Ok(IDLE_POLL);
            }
            _ => {}
        }
        // No runner that qualifies: the trunk stays untested (a forced run is not forgotten).
        if !self.embedded_may_run(&cfg) && !self.remote_ready(&cfg) {
            if forced {
                rt.keep_forced();
            }
            return Ok(v.poll);
        }
        rt.nice.store(
            v.mode == Mode::Idle && !forced,
            std::sync::atomic::Ordering::SeqCst,
        );
        if self.ext.gate.is_closed() {
            // A collection is running: do not start a run that would only wait at the gate (a forced
            // verification is not forgotten).
            if forced {
                rt.keep_forced();
            }
            return Ok(Duration::from_millis(200));
        }
        let full = forced
            && rt
                .full_wanted
                .swap(false, std::sync::atomic::Ordering::SeqCst);
        let green = self.vstate(|s| s.green.as_ref().map(|g| g.tx));
        let verified = green.is_some_and(|g| g >= tip);
        let attempted = rt.attempted.load(std::sync::atomic::Ordering::SeqCst) == tip;
        // An open incident on an unchanged tip is looked at again now and then: a failure caused by
        // the environment would otherwise stay open until someone lands or forces a verification.
        let recheck = attempted
            && self.vstate(|s| s.incident.is_some() || s.inconclusive.is_some())
            && (*lock(&rt.last_end)).is_some_and(|end| end.elapsed() >= v.incident_recheck);
        let idle_full = !forced && verified && self.idle_full_due(&v, tip);
        if !forced && !idle_full && (verified || (attempted && !recheck)) {
            return Ok(v.poll);
        }
        if !forced && let Some(end) = *lock(&rt.last_end) {
            let since = end.elapsed();
            if since < v.min_pause {
                return Ok((v.min_pause - since).min(v.poll.max(Duration::from_millis(20))));
            }
        }
        rt.cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        rt.preempted
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if idle_full {
            rt.idle_full.store(tip, std::sync::atomic::Ordering::SeqCst);
        }
        if !rt.chained.swap(false, std::sync::atomic::Ordering::SeqCst) {
            lock(&rt.breakdown).clear();
        }
        let result = self.verify_round(&cfg, &v, full || idle_full, idle_full);
        rt.idle_full.store(0, std::sync::atomic::Ordering::SeqCst);
        let runs = lock(&rt.breakdown).clone();
        if runs.iter().any(|r| r["ok"] == false) {
            self.update_state(|s| s.breakdown = Some(json!({"tip": tip, "runs": runs})))?;
        }
        let ran_ms = self.run_ms();
        // Cleared first: `cancel_run` sets the flag under the same lock only while a round runs.
        self.clear_running();
        let cancelled = rt.cancel.swap(false, std::sync::atomic::Ordering::SeqCst)
            && result
                .as_ref()
                .is_err_and(|e| e.details["reason"] == CANCELLED);
        if rt
            .preempted
            .swap(false, std::sync::atomic::Ordering::SeqCst)
            && cancelled
        {
            // Nobody asked for this round and nobody asked to stop it: nothing is held or counted, and
            // the pause is still the one of the round before.
            self.vevent(
                json!({"phase": "cancelled", "tip": tip, "ms": ran_ms, "why": "new_change"}),
            );
            return Ok(Duration::ZERO);
        }
        *lock(&rt.last_end) = Some(Instant::now());
        // Also when it ran nothing or a person stopped it: once per tip.
        if idle_full && (cancelled || result.is_ok()) {
            self.update_state(|s| s.full_tried = Some(tip))?;
        }
        if cancelled {
            rt.cancelled
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // A run that was queued behind this one is dropped too: nothing starts again by itself.
            rt.take_forced();
            rt.full_wanted
                .store(false, std::sync::atomic::Ordering::SeqCst);
            *lock(&rt.hold) = Some(self.store.tip().0);
            self.vevent(json!({"phase": "cancelled", "tip": tip, "ms": ran_ms}));
        }
        rt.rounds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if cancelled {
            return Ok(v.poll);
        }
        result?;
        Ok(Duration::ZERO)
    }

    /// Runs the project's `busy_when`, if any: whether the machine is busy by its own account. A failure
    /// to run it counts as free and is noted once per distinct text, not on every poll.
    fn busy_by_project(&self, v: &Verify) -> bool {
        let Some(command) = &v.busy_when else {
            return false;
        };
        let dir = self.verify_dir();
        let dir = if dir.is_dir() {
            dir
        } else {
            std::env::temp_dir()
        };
        let Ok(permit) = self.exec_permit() else {
            return false;
        };
        let ran = self.run_project_shell(&crate::run::RunSpec {
            permit,
            command,
            dir: &dir,
            env: &[],
            passthrough: &[],
            timeout: Some(BUSY_TIMEOUT),
            pid_dir: None,
            cancel: None,
        });
        match busy_verdict(ran) {
            Load::Occupied => true,
            Load::Free => false,
            Load::Failed(why) => {
                let mut last = lock(&self.ext.verify.busy_note);
                if last.as_deref() != Some(why.as_str()) {
                    self.vevent(json!({"phase": "busy_when_failed", "why": clip(&why, 200)}));
                    *last = Some(why);
                }
                false
            }
        }
    }

    // ---- one round ----

    /// One verification round. With `full` (`jig verify --now --full`, F13) the round runs the whole battery
    /// even when the tip is already green, and never asks `affected` nor skips a group. Otherwise
    /// `[verify] green` says what runs (D114), under the rules from before the tip's own change. `idle`: the
    /// full run of `full_when_idle`, which chains no other one.
    fn verify_round(
        &self,
        cfg: &Arc<ProjectConfig>,
        v: &Verify,
        full: bool,
        idle: bool,
    ) -> Result<()> {
        let rt = &self.ext.verify;
        let tip = self.store.tip();
        // Said once and not tried again until the tip changes: the background verifier neither loops
        // nor goes quiet.
        if let Err(e) = cfg.verify.removed_keys() {
            self.block(tip.0, e.message)?;
            rt.attempted
                .store(tip.0, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        lock(&rt.said).clear();
        lock(&rt.reporters).clear();
        let tip_rec = self.store.record(tip)?;
        let asked = cfg.rules();
        // What is in force is written down before this round's own green could stand for it.
        self.note_rules(cfg, tip.0)?;
        let rules = self.effective_rules(&asked);
        let level = rules.green;
        // Rules waiting for a person never force it: they can wait for a long time.
        let full = v.battery && full;
        let check_only = !full && level == GreenLevel::Check;
        let mut info = RoundInfo {
            ignored_full_every: cfg.verify.ignored_full_every(level),
            rules,
            asked,
            ..RoundInfo::default()
        };
        let green = self.vstate(|s| s.green.clone());
        let green_full = self.vstate(|s| s.green_full.clone());
        // What "changed since the last green" means: the last one that ran tests.
        let tested = self.vstate(|s| s.tested().cloned());
        let base = if check_only {
            green.clone()
        } else {
            tested.clone()
        };
        // The marker this round is about.
        let proof = if full { &green_full } else { &base };
        if let Some(g) = proof {
            if g.tx >= tip.0 {
                rt.attempted
                    .store(tip.0, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
            // The same tree, unless the rules ask more than when it was proven.
            if g.manifest == tip_rec.manifest && !info.previous_rules() {
                info.not_run = g.not_run.clone();
                info.untested = !(g.kind.is_empty() && g.scope != "check")
                    && !self.vstate(|s| {
                        [&s.green_tested, &s.green_full]
                            .into_iter()
                            .flatten()
                            .any(|t| t.manifest == g.manifest)
                    });
                // The same tree: its proof is the one of the earlier green.
                let earlier = Some(g.runner.clone());
                self.mark_green(&tip_rec, "unchanged", g.run.clone(), earlier, &info)?;
                rt.attempted
                    .store(tip.0, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
        }
        // `whole` is the battery and groups of the rules in force: a receipt of it, such as the full run
        // before a release, satisfies them.
        if v.battery
            && let Some(name) = self.green_receipt(&tip_rec.manifest, &v.whole())
        {
            self.mark_green(&tip_rec, "receipt", Some(name), None, &info)?;
            rt.attempted
                .store(tip.0, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        self.vevent(json!({"phase": "start", "tip": tip.0, "green": green.as_ref().map(|g| g.tx)}));
        let tip_manifest = self.store.manifest(tip)?;
        // A full round reports every zone as touched: it proves the whole battery, not the last stretch.
        let (changed, base_tx) = match &base {
            _ if full => (Vec::new(), 0),
            Some(g) => (
                changed_lines(&self.store.manifest(TxId(g.tx))?, &tip_manifest),
                g.tx,
            ),
            None => (Vec::new(), 0),
        };
        let since_full = self.vstate(|s| s.since_full);
        let full_due = full
            || tested.is_none()
            || (level == GreenLevel::Full && since_full + 1 >= v.full_every);
        // Skip rules never apply to a run that must be the whole battery.
        let may_skip = !full_due && (level == GreenLevel::Affected || v.affected.is_some());
        let mut groups = Vec::new();
        for group in &info.rules.groups {
            match &group.unless_changed {
                Some(paths) if may_skip && !any_changed(paths, &changed) => {
                    info.not_run.push(NotRun::new(
                        format!("grupo {}", group.name),
                        format!("nada cambió bajo {} desde @{base_tx}", paths.join(", ")),
                    ));
                }
                _ => groups.push(group.command.clone()),
            }
        }
        let check_line = check_only.then(|| {
            let zones = cfg.zone_list().unwrap_or_default();
            let env = zone_exports(&zones, &changed, base_tx == 0);
            format!("{env}{}", v.check.as_deref().unwrap_or(&v.command))
        });
        if check_only {
            info.not_run = vec![NotRun::new(
                "las pruebas",
                "[verify] green = \"check\": solo se compila",
            )];
        }
        self.set_running("run", tip.0, 0);
        let started = Instant::now();
        let what = match &check_line {
            Some(line) => What::Command {
                command: line,
                timeout: v.timeout,
                scope: "check",
            },
            None => What::Select(Select {
                v,
                changed: &changed,
                base_tx,
                tip_tx: tip.0,
                full_due,
                groups,
            }),
        };
        let mut ex = self.exec_in_verify(
            cfg,
            ExecPlan {
                tree: &tip_manifest,
                regen: &[],
                what,
            },
        )?;
        if ex.scope == "full" && info.not_run.iter().any(|n| n.what.starts_with("grupo ")) {
            ex.scope = "affected";
        }
        info.selected = std::mem::take(&mut ex.selected);
        if ex.scope == "affected" {
            let why = match info.selected.as_slice() {
                [] => "los cambios no tocan ningún paquete según [verify] affected".to_string(),
                picked => format!(
                    "el selector [verify] affected solo eligió: {}",
                    clip(&picked.join(" "), 600)
                ),
            };
            info.not_run
                .push(NotRun::new("el resto de la batería", why));
        }
        // The battery answered: a change that enters from now on does not stop what follows.
        rt.idle_full.store(0, std::sync::atomic::Ordering::SeqCst);
        if let Some(why) = &ex.fallback {
            self.vevent(json!({"phase": "affected_fallback", "tip": tip.0, "why": clip(why, 200)}));
        }
        rt.round_full
            .store(ex.scope == "full", std::sync::atomic::Ordering::SeqCst);
        let Some(out) = ex.run.clone() else {
            // `affected` said nothing with tests changed since the green: the green still holds.
            info.not_run.push(NotRun::new(
                "la batería",
                "los cambios desde el último verde no tocan nada con pruebas",
            ));
            let who = lock(&rt.ran_by)
                .take()
                .unwrap_or_else(super::provenance::local);
            let proof = green.as_ref().and_then(|g| g.run.clone());
            self.mark_green(&tip_rec, "unchanged", proof, Some(who), &info)?;
            // A runner's "nothing to test" brings the full battery closer, like a run of a selection.
            if ex.by.is_some() {
                self.update_state(|s| s.since_full += 1)?;
            }
            rt.attempted
                .store(tip.0, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        };
        self.note_step("batería", ex.scope, &out);
        let (receipt, tests) =
            self.record_run(&tip_rec.manifest, &ex.ran_as, ex.scope, &out, tip.0, false)?;
        if ex.scope == "full" {
            self.update_state(|s| s.full_tried = Some(tip.0))?;
        }
        let detected_ms = now_ms();
        if out.success() {
            if ex.scope == "full" {
                self.release_holds(ex.by.as_deref(), tip.0)?;
            }
            self.mark_green(&tip_rec, ex.scope, Some(receipt), None, &info)?;
        } else {
            self.vevent(json!({"phase": "fail", "tip": tip.0, "ms": started.elapsed().as_millis() as u64, "tests": tests,
                "not_run": info.all_not_run(), "previous_rules": info.previous_rules()}));
            if info.previous_rules() {
                let change = self.vstate(|s| s.rules_change).unwrap_or(tip.0);
                self.block(
                    tip.0,
                    format!(
                        "@{} no pasa con las reglas anteriores al cambio de jig.toml @{change}. Si ese cambio las arregla o deben dejar de valer, lo acepta una persona: {}",
                        tip.0,
                        super::green::accept_command(change)
                    ),
                )?;
            }
            let open = self.vstate(|s| s.incident.is_some());
            if no_signal(&out) {
                // A time limit or a missing command says nothing about the change: no search, no reversion,
                // no culprit and no incident (F9): the run is only recorded as without a result.
                self.open_incident(IncidentSpec {
                    reason: "no_signal",
                    tip: tip.0,
                    green: green.as_ref().map(|g| g.tx),
                    suspects: vec![tip.0],
                    responsible: responsible_of(&tip_rec),
                    tests: tests.clone(),
                    output: &out.output,
                    runs: 1,
                })?;
            } else if open {
                self.refresh_incident(tip.0, &tests, &out)?;
            } else {
                // A full run that fails is searched from the last full green: the changes the fast level
                // let through are suspects too (F13).
                let searched_from = if ex.scope == "full" {
                    green_full.as_ref().or(base.as_ref())
                } else {
                    base.as_ref()
                };
                self.heal(
                    cfg,
                    v,
                    Failing {
                        tip_rec: &tip_rec,
                        tip_manifest: &tip_manifest,
                        green: searched_from,
                        info: &info,
                        command: &ex.command,
                        // The repeat runs `command`: the whole battery when `ran_as` differs.
                        scope: if ex.ran_as == ex.command {
                            ex.scope
                        } else {
                            "full"
                        },
                        first: &out,
                        first_tests: &tests,
                        detected_ms,
                        env: &ex.env,
                    },
                )?;
            }
        }
        rt.attempted
            .store(tip.0, std::sync::atomic::Ordering::SeqCst);
        if full && !idle && self.store.tip() != tip {
            // The full run reverted a culprit: the new tip gets its full verification right away (usually a
            // receipt of the search's own run), so the full marker does not wait for another request.
            rt.chained.store(true, std::sync::atomic::Ordering::SeqCst);
            rt.force_full();
        }
        Ok(())
    }

    /// `@verde` moves to `rec` (and `@verde-completo` too when the green proves the full battery); an open
    /// incident closes, except one a full run found that only a fast green does not settle.
    fn mark_green(
        &self,
        rec: &TxRecord,
        scope: &str,
        run: Option<String>,
        runner: Option<serde_json::Value>,
        info: &RoundInfo,
    ) -> Result<()> {
        let now = now_ms();
        let kind = kind_text(scope, info);
        // A green by compiling proves nothing about the tests, and neither does repeating it.
        let tested = scope != "check" && !info.untested;
        let mut closed = None;
        // Who proved it: as told, or what the receipt says.
        let proof = runner.unwrap_or_else(|| {
            run.as_deref().map_or(serde_json::Value::Null, |name| {
                super::provenance::of_receipt(&self.receipts(), &rec.manifest, name)
            })
        });
        self.update_state(|s| {
            // Whatever the run was called, something left out is not the full battery.
            let full_now = (state::is_full_scope(scope)
                || (scope == "unchanged"
                    && s.green_full
                        .as_ref()
                        .is_some_and(|g| g.manifest == rec.manifest)))
                && info.not_run.is_empty();
            let closes = s.incident.as_ref().is_some_and(|i| !i.full || full_now);
            if let Some(inc) = s.incident.take_if(|_| closes) {
                s.stats.ms_broken_total += now.saturating_sub(inc.broken_since_ms);
                let by_revert = matches!(rec.kind, TxKind::Revert { .. });
                let done = ClosedIncident::of(inc, now, rec.id.0, by_revert, None);
                closed = Some(done.clone());
                s.history.push(done);
                let excess = s.history.len().saturating_sub(state::HISTORY_KEEP);
                s.history.drain(..excess);
            }
            s.inconclusive = None;
            let green = Green {
                tx: rec.id.0,
                manifest: rec.manifest,
                time_ms: now,
                scope: scope.to_string(),
                run: run.clone(),
                runner: proof.clone(),
                kind: kind.clone(),
                not_run: info.all_not_run(),
                previous_rules: info.previous_rules(),
            };
            if full_now {
                s.green_full = Some(green.clone());
            }
            if tested {
                s.green_tested = Some(green.clone());
            }
            // What the tip's rules ask for applies once a green satisfies the ones before them. What
            // they loosen stays pending until a person accepts it.
            let satisfies = match info.rules.green {
                GreenLevel::Full => full_now,
                GreenLevel::Affected => tested,
                GreenLevel::Check => true,
            };
            if satisfies {
                let now = s.rules.as_ref().map(|base| s.raised.on(base));
                let adopted = now.map_or_else(|| info.asked.clone(), |now| now.adopt(&info.asked));
                if super::green::waived(&adopted, &info.asked).is_empty() {
                    s.rules_change = None;
                }
                s.rules = Some(adopted);
                s.raised = Default::default();
            }
            s.blocked = None;
            s.green = Some(green);
            match scope {
                "receipt" => s.stats.receipts_reused += 1,
                "unchanged" => {}
                _ => s.stats.green_runs += 1,
            }
            match scope {
                "affected" => s.since_full += 1,
                "full" => s.since_full = 0,
                _ => {}
            }
        })?;
        self.vevent(
            json!({"phase": "green", "tip": rec.id.0, "scope": scope, "kind": kind,
            "not_run": info.all_not_run(), "previous_rules": info.previous_rules()}),
        );
        if matches!(scope, "receipt" | "unchanged") {
            self.note_run(&super::runs::RunNote {
                scope,
                tip: rec.id.0,
                started_ms: now,
                finished_ms: now,
                ok: true,
                receipt: run.as_deref(),
                output: None,
                failing: &[],
                runner: proof,
            });
        }
        self.note_green_moved();
        if let Some(done) = closed {
            self.vevent(json!({
                "phase": "incident_closed", "incident": done.id, "closed_by": rec.id.0, "record": done,
            }));
        }
        Ok(())
    }

    /// The incident stays open and learns the new tip's failure.
    fn refresh_incident(&self, tip: u64, tests: &[String], out: &CommandOutcome) -> Result<()> {
        let summary = summarize(&out.output, tests);
        let tail = excerpt_of(&out.output);
        // Changes that entered after the incident opened and that the failure points to are suspects too:
        // their authors can recognise them (the responsible stays the same single owner).
        let after = self.vstate(|s| s.incident.as_ref().map_or(tip, |i| i.tip));
        let mut more = Vec::new();
        if tip > after {
            let records = self.store.records(after + 1..=tip)?;
            let paths: Vec<Vec<String>> = records
                .iter()
                .map(|r| {
                    r.changes
                        .iter()
                        .map(|c| c.path.as_str().to_string())
                        .collect()
                })
                .collect();
            let scores = hint_scores(&paths, &out.output);
            let best = scores.iter().copied().max().unwrap_or(0);
            for (r, score) in records.iter().zip(scores) {
                if score > 0 && score == best {
                    more.push(r.id.0);
                }
            }
        }
        self.update_state(|s| {
            if let Some(inc) = &mut s.incident {
                for t in &more {
                    if !inc.suspects.contains(t) && inc.suspects.len() < TESTS_KEEP * 2 {
                        inc.suspects.push(*t);
                    }
                }
                inc.tip = tip;
                inc.tests = tests.iter().take(TESTS_KEEP).cloned().collect();
                inc.summary = summary;
                inc.output_tail = tail;
            }
        })
    }

    // ---- failing: repeat, search, revert or incident ----

    /// The rerun command for `failure`, when the project configured an analyzer and a template and the
    /// analysis names what failed (contract F7 §4).
    /// From `[verify] rerun` when there is one; otherwise derived from `command`, the battery that
    /// failed, when it is a test runner jig knows.
    fn narrow_command(v: &Verify, command: &str, failure: Option<&Failure>) -> Option<String> {
        match &v.rerun {
            Some(template) => expand_rerun(template, failure?, v.format.as_ref()?),
            None => auto_rerun(command, failure?, v.format.as_ref()?),
        }
    }

    // lang:begin
    /// Runs `command` on `manifest` in the verifier folder and records the run.
    fn run_and_record(
        &self,
        cfg: &Arc<ProjectConfig>,
        v: &Verify,
        f: &Failing<'_>,
        command: &str,
        scope: &'static str,
        why: &str,
    ) -> Result<(CommandOutcome, String, Vec<String>)> {
        let line = crate::affected::with_env(f.env, command);
        let ex = self.exec_in_verify(
            cfg,
            ExecPlan {
                tree: f.tip_manifest,
                regen: &[],
                what: What::Command {
                    command: &line,
                    timeout: v.timeout,
                    scope,
                },
            },
        )?;
        let out = ex.run.clone().ok_or_else(|| {
            JigError::internal(tr!(es: "la repetición no corrió", en: "the repeat did not run"))
        })?;
        self.note_step(why, scope, &out);
        let (receipt, tests) = self.record_run(
            &f.tip_rec.manifest,
            command,
            scope,
            &out,
            f.tip_rec.id.0,
            scope == "narrow",
        )?;
        let skipped = f.info.not_run.iter().any(|n| n.what.starts_with("grupo "));
        if out.success() && scope == "full" && command == f.command && !skipped {
            self.release_holds(ex.by.as_deref(), f.tip_rec.id.0)?;
        }
        Ok((out, receipt, tests))
    }
    // lang:end

    // lang:begin
    /// What a search with no green starts from: the first change with a test command, run now with
    /// what failed on the tip. `Err` says why no change can be told apart from another.
    fn prove_base(
        &self,
        cfg: &Arc<ProjectConfig>,
        v: &Verify,
        f: &Failing<'_>,
        command: &str,
        scope: &'static str,
    ) -> Result<std::result::Result<state::Green, String>> {
        let tip = f.tip_rec.id.0;
        // By what that tree itself asks: the rules in force come from later ones.
        let first = (1..tip).find(|tx| {
            self.config_at(*tx)
                .is_some_and(|c| c.verify_resolved().is_some())
        });
        let Some(base) = first else {
            return Ok(Err(
                tr!(es: "nunca hubo un @verde y no hay ningún cambio anterior con orden de prueba: no se puede saber qué cambio las rompió, así que no se culpa ni se revierte a nadie. Arréglalo con un cambio nuevo.", en: "there has never been a @verde and no earlier change has a test command: which change broke the tests cannot be known, so nobody is blamed and nothing is reverted. Fix it with a new change."),
            ));
        };
        let manifest = self.store.manifest(TxId(base))?;
        let hash = self.store.put_manifest(&manifest)?;
        let line = crate::affected::with_env(f.env, command);
        let mut ex = self.exec_in_verify(
            cfg,
            ExecPlan {
                tree: &manifest,
                regen: &[],
                what: What::Command {
                    command: &line,
                    timeout: v.timeout,
                    scope,
                },
            },
        )?;
        let out = ex.run.take().ok_or_else(|| {
            JigError::internal(tr!(es: "la corrida no corrió", en: "the run did not happen"))
        })?;
        self.note_step("sobre el primer cambio con pruebas", scope, &out); // lang:data
        let (receipt, _) = self.record_run(&hash, command, scope, &out, tip, true)?;
        if !out.success() {
            return Ok(Err(
                tr!(es: "nunca hubo un @verde y las pruebas tampoco pasan en @{base}, el primer cambio con orden de prueba: no se puede saber qué cambio las rompió, así que no se culpa ni se revierte a nadie. Arréglalo con un cambio nuevo.", en: "there has never been a @verde and the tests do not pass on @{base} either, the first change with a test command: which change broke them cannot be known, so nobody is blamed and nothing is reverted. Fix it with a new change."),
            ));
        }
        Ok(Ok(state::Green {
            tx: base,
            manifest: hash,
            time_ms: now_ms(),
            scope: scope.to_string(),
            run: Some(receipt),
            kind: String::new(),
            not_run: Vec::new(),
            previous_rules: false,
            runner: Value::Null,
        }))
    }
    // lang:end

    /// The directories `package` depends on, from the project's `deps` command (F7 §5); empty without
    /// one, or when it fails.
    fn deps_dirs(&self, cfg: &Arc<ProjectConfig>, v: &Verify, package: &str) -> Vec<String> {
        let Some(command) = &v.deps else {
            return Vec::new();
        };
        // The name comes from a run's output, which may be a runner's.
        if !jig_heal::safe_name(package) {
            return Vec::new();
        }
        let result = self.with_folder(VERIFY_ID, |ctx| {
            let dir = ctx.path().join(".jig");
            std::fs::create_dir_all(&dir)?;
            let output = dir.join("deps.out");
            let _ = std::fs::remove_file(&output);
            let line = format!(
                "export JIG_PACKAGE={}; ( {command} ) > {}",
                shell_quote(package),
                shell_quote(&output.to_string_lossy())
            );
            let out = ctx.run(&line, cfg, Some(v.affected_timeout))?;
            let root = ctx.path().to_string_lossy().into_owned();
            Ok(if out.success() {
                std::fs::read_to_string(&output)
                    .unwrap_or_default()
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .filter_map(|l| match l.strip_prefix(&format!("{root}/")) {
                        Some(rel) => Some(rel.to_string()),
                        None if l.starts_with('/') => None,
                        None => Some(l.to_string()),
                    })
                    .take(5000)
                    .collect()
            } else {
                Vec::new()
            })
        });
        result.unwrap_or_default()
    }

    /// Counts this round in the per-test history and returns the labels that are known to be unstable and
    /// have not failed `flaky_threshold` rounds in a row (they do not trigger a search, F7 §9).
    fn record_failures(&self, labels: &[String], threshold: u32) -> Result<Vec<String>> {
        let now = now_ms();
        let mut quiet = Vec::new();
        self.update_state(|s| {
            for (name, rec) in s.test_history.iter_mut() {
                if !labels.contains(name) {
                    rec.consecutive = 0;
                }
            }
            for l in labels {
                let rec = s.test_history.entry(l.clone()).or_default();
                rec.fails += 1;
                rec.consecutive += 1;
                rec.last_ms = now;
                if rec.flaky_passes > 0 && rec.consecutive < threshold {
                    quiet.push(l.clone());
                }
            }
            prune_history(&mut s.test_history);
        })?;
        Ok(quiet)
    }

    /// The tests of a failure that passed on the repeat count as unstable.
    fn record_flaky_passes(&self, labels: &[String]) -> Result<()> {
        let now = now_ms();
        self.update_state(|s| {
            for l in labels {
                let rec = s.test_history.entry(l.clone()).or_default();
                rec.flaky_passes += 1;
                rec.consecutive = 0;
                rec.last_ms = now;
            }
            prune_history(&mut s.test_history);
        })
    }

    /// A failure that says nothing about any change (unstable tests or the environment): recorded as
    /// flaky, nobody is blamed or reverted and `@verde` does not move; a later run looks again.
    fn dismiss_failure(
        &self,
        tip: u64,
        tests: &[String],
        labels: &[String],
        why: &str,
    ) -> Result<()> {
        self.record_flaky_passes(labels)?;
        let note = Flaky {
            tip,
            tests: tests.to_vec(),
            time_ms: now_ms(),
        };
        self.update_state(|s| {
            s.stats.flaky += 1;
            s.flaky.push(note);
            let excess = s.flaky.len().saturating_sub(state::HISTORY_KEEP);
            s.flaky.drain(..excess);
        })?;
        self.vevent(json!({"phase": "flaky", "tip": tip, "tests": tests, "why": why}));
        Ok(())
    }

    /// Whether `r` changes nothing the battery compiles or runs, so it cannot be the culprit: only
    /// scheduling keys of `[verify]` in `jig.toml`, and paths the project's `affected` maps to nothing.
    fn cannot_break_the_battery(
        &self,
        cfg: &Arc<ProjectConfig>,
        v: &Verify,
        r: &TxRecord,
    ) -> Result<bool> {
        let paths = record_paths(r);
        if paths.is_empty() || !matches!(r.kind, TxKind::Land) {
            return Ok(false);
        }
        let before = self.store.manifest(TxId(r.id.0 - 1))?;
        let after = self.store.manifest(r.id)?;
        if paths.iter().any(|p| p == CONFIG_FILE) {
            let text = |m: &Manifest| {
                m.entries
                    .iter()
                    .find(|(p, _)| p.as_str() == CONFIG_FILE)
                    .and_then(|(_, e)| self.store.read(&e.hash).ok())
                    .and_then(|b| String::from_utf8(b).ok())
            };
            match (text(&before), text(&after)) {
                (Some(a), Some(b)) if same_battery(&a, &b) => {}
                _ => return Ok(false),
            }
        }
        let changed: Vec<String> = changed_lines(&before, &after)
            .into_iter()
            .filter(|l| !l.ends_with(&format!("\t{CONFIG_FILE}")))
            .collect();
        if changed.is_empty() {
            return Ok(true);
        }
        if v.affected.is_none() {
            return Ok(false);
        }
        let ex = self.exec_in_verify(
            cfg,
            ExecPlan {
                tree: &after,
                regen: &[],
                what: What::Ask(Select {
                    v,
                    changed: &changed,
                    base_tx: r.id.0 - 1,
                    tip_tx: r.id.0,
                    full_due: false,
                    groups: v.rules.groups.iter().map(|g| g.command.clone()).collect(),
                }),
            },
        )?;
        Ok(ex.scope == "unchanged")
    }

    /// A build, format or lint error names its files and does not come and go: the last change since
    /// the green that touched them is reverted, with no repeat and no look at the green (a test that
    /// fails there says nothing about code that does not compile). `false` when the failure is of
    /// another kind or no change since the green touched those files.
    fn revert_static(
        &self,
        cfg: &Arc<ProjectConfig>,
        v: &Verify,
        f: &Failing<'_>,
        failure: Option<&Failure>,
    ) -> Result<bool> {
        let files = static_error_files(&f.first.output);
        let Some(green) = f.green else {
            return Ok(false);
        };
        if files.is_empty() {
            return Ok(false);
        }
        let tip = f.tip_rec.id.0;
        let green_manifest = self.store.manifest(TxId(green.tx))?;
        let (records, _) = self.search_chain(green.tx, tip, &green_manifest, cfg)?;
        let undone = self.reverts_in_force()?;
        let touched: Vec<(u64, Vec<String>)> = records
            .iter()
            .filter(|r| !undone.iter().any(|(_, of)| *of == r.id.0))
            .map(|r| (r.id.0, record_paths(r)))
            .collect();
        let Some(culprit) = last_touching(&touched, &files).pop_last() else {
            return Ok(false);
        };
        let Some(culprit_rec) = records.iter().find(|r| r.id.0 == culprit) else {
            return Ok(false);
        };
        let tests = failure.map(Failure::labels).unwrap_or_default();
        let output = f.first.output.as_str();
        let incident = |reason: &'static str, output: &str| {
            self.open_or_merge(IncidentSpec {
                reason,
                tip,
                green: Some(green.tx),
                suspects: vec![culprit],
                responsible: responsible_of(culprit_rec),
                tests: tests.clone(),
                output,
                runs: 1,
            })
        };
        if only_rules(culprit_rec) {
            self.hold_rules_change(culprit_rec, tip, &tests, output)?;
            incident("culprit_only_rules", output)?;
        } else if !v.auto_revert {
            incident("auto_revert_off", output)?;
        } else if !may_revert(culprit_rec) {
            incident("culprit_not_revertible", output)?;
        } else {
            self.set_running("revert", tip, 1);
            let before = self.store.manifest(TxId(culprit - 1))?;
            let after = self.store.manifest(TxId(culprit))?;
            let verdict = self.revert(
                cfg,
                &Reverting {
                    culprit: culprit_rec,
                    before: &before,
                    after: &after,
                    tested: None,
                    tests: &tests,
                    output,
                    runs: 1,
                    search_runs: 0,
                    detected_ms: f.detected_ms,
                },
            )?;
            match verdict {
                Reverted::Done | Reverted::Held => {}
                Reverted::Frozen(why) => incident("frozen", &format!("{output}\n[{why}]"))?,
                Reverted::Unclean(why) => incident(
                    "revert_not_clean",
                    &format!("{output}\n[no se pudo deshacer limpio: {why}]"),
                )?,
                Reverted::NeedsRegeneration(why) => {
                    incident("revert_needs_regeneration", &format!("{output}\n[{why}]"))?
                }
                Reverted::TipMoving => incident("tip_moving", output)?,
            }
        }
        Ok(true)
    }

    fn heal(&self, cfg: &Arc<ProjectConfig>, v: &Verify, f: Failing<'_>) -> Result<()> {
        let tip = f.tip_rec.id;
        // Without `failure_format` the analyzer is recognized from what failed.
        let mut v = v.clone();
        if v.format.is_none() {
            v.format = detect(&f.first.output);
        }
        let v = &v;
        let first_failure = v
            .format
            .as_ref()
            .map(|fm| parse_failure(fm, &f.first.output))
            .filter(|x| !x.is_empty());
        if self.revert_static(cfg, v, &f, first_failure.as_ref())? {
            return Ok(());
        }
        let mut narrow = Self::narrow_command(v, f.command, first_failure.as_ref());
        self.set_running("repeat", tip.0, 1);
        let (mut command, mut scope): (String, &'static str) = match &narrow {
            Some(c) => (c.clone(), "narrow"),
            None => (f.command.to_string(), f.scope),
        };
        let (mut second, mut receipt2, mut tests2) =
            self.run_and_record(cfg, v, &f, &command, scope, "repetición")?;
        // A derived command whose failure names nothing may simply not work here.
        let unread = v.rerun.is_none()
            && !no_signal(&second)
            && v.format
                .as_ref()
                .is_some_and(|fm| parse_failure(fm, &second.output).is_empty());
        if narrow.is_some() && (second.success() || unread) {
            // It did not fail alone: only the full command can say whether it was unstable.
            narrow = None;
            command = f.command.to_string();
            scope = f.scope;
            (second, receipt2, tests2) =
                self.run_and_record(cfg, v, &f, &command, scope, "repetición entera")?;
        }
        if second.success() {
            let note = Flaky {
                tip: tip.0,
                tests: f.first_tests.to_vec(),
                time_ms: now_ms(),
            };
            let labels = first_failure
                .as_ref()
                .map(Failure::labels)
                .unwrap_or_default();
            self.record_flaky_passes(&labels)?;
            self.update_state(|s| {
                s.stats.flaky += 1;
                s.flaky.push(note);
                let excess = s.flaky.len().saturating_sub(state::HISTORY_KEEP);
                s.flaky.drain(..excess);
            })?;
            self.vevent(json!({"phase": "flaky", "tip": tip.0, "tests": f.first_tests}));
            let mut info = f.info.clone();
            let mut scope = f.scope;
            if scope == "full" {
                // The repeat ran the whole battery; what was skipped stays skipped.
                info.not_run.retain(|n| n.what != "el resto de la batería");
                if info.not_run.iter().any(|n| n.what.starts_with("grupo ")) {
                    scope = "affected";
                }
            }
            return self.mark_green(f.tip_rec, scope, Some(receipt2), None, &info);
        }
        if no_signal(&second) || no_signal(f.first) {
            return self.open_incident(IncidentSpec {
                reason: "no_signal",
                tip: tip.0,
                green: f.green.map(|g| g.tx),
                suspects: vec![tip.0],
                responsible: responsible_of(f.tip_rec),
                tests: tests2,
                output: &second.output,
                runs: 2,
            });
        }
        // Two runs that failed in different tests reproduced nothing (a loaded machine fails one test
        // now and another later): only what fails again on its own is evidence against a change.
        let mut confirmed: Option<Failure> = None;
        if let (Some(fm), Some(a)) = (&v.format, &first_failure) {
            let b = parse_failure(fm, &second.output);
            if !a.tests.is_empty()
                && !b.tests.is_empty()
                && !a.tests.iter().any(|t| b.tests.iter().any(|u| u.id == t.id))
            {
                let mut labels = a.labels();
                labels.extend(b.labels());
                let tests = labels.clone();
                let why = "las dos corridas fallaron en pruebas distintas";
                let Some(cmd) = Self::narrow_command(v, f.command, Some(&b)) else {
                    return self.dismiss_failure(tip.0, &tests, &labels, why);
                };
                let (third, _, tests3) =
                    self.run_and_record(cfg, v, &f, &cmd, "narrow", "confirmación")?;
                if third.success() {
                    return self.dismiss_failure(tip.0, &tests, &labels, why);
                }
                if no_signal(&third) {
                    return self.open_incident(IncidentSpec {
                        reason: "no_signal",
                        tip: tip.0,
                        green: f.green.map(|g| g.tx),
                        suspects: vec![tip.0],
                        responsible: responsible_of(f.tip_rec),
                        tests: tests3,
                        output: &third.output,
                        runs: 3,
                    });
                }
                confirmed = Some(b);
                command = cmd;
                scope = "narrow";
                narrow = Some(command.clone());
                second = third;
                tests2 = tests3;
            }
        }
        // What failed, from both runs.
        let mut failure = match &confirmed {
            Some(b) => b.clone(),
            None => first_failure.clone().unwrap_or_default(),
        };
        if confirmed.is_none()
            && let Some(fm) = &v.format
        {
            merge_failure(&mut failure, parse_failure(fm, &second.output));
        }
        // Unstable tests that have not failed enough rounds in a row are left alone.
        let mut quiet: Vec<String> = Vec::new();
        if !failure.is_empty() {
            quiet = self.record_failures(&failure.labels(), v.flaky_threshold)?;
        }
        if !quiet.is_empty() {
            let active: Vec<&FailedTest> = failure
                .tests
                .iter()
                .filter(|t| !quiet.contains(&t.id.label()))
                .collect();
            let only_quiet =
                active.is_empty() && failure.failed_packages.is_empty() && failure.extra.is_empty();
            if only_quiet {
                let time_ms = now_ms();
                self.update_state(|s| {
                    s.stats.suppressed += 1;
                    s.suppressed.push(state::Suppressed {
                        tip: tip.0,
                        tests: quiet.clone(),
                        time_ms,
                    });
                    let excess = s.suppressed.len().saturating_sub(state::HISTORY_KEEP);
                    s.suppressed.drain(..excess);
                })?;
                self.vevent(json!({"phase": "suppressed", "tip": tip.0, "tests": quiet}));
                return Ok(());
            }
            let rest = restrict(&failure, &|t| !quiet.contains(&t.id.label()));
            let rest = Failure {
                extra: failure.extra.clone(),
                failed_packages: failure.failed_packages.clone(),
                ..rest
            };
            if let Some(cmd) = Self::narrow_command(v, f.command, Some(&rest)) {
                failure = rest;
                narrow = Some(cmd.clone());
                command = cmd;
                scope = "narrow";
            }
        }
        let all_tests: Vec<String> = if failure.is_empty() {
            f.first_tests
                .iter()
                .chain(&tests2)
                .fold(Vec::new(), |mut acc, t| {
                    if !acc.contains(t) && acc.len() < TESTS_KEEP {
                        acc.push(t.clone());
                    }
                    acc
                })
        } else {
            failure.labels().into_iter().take(TESTS_KEEP).collect()
        };
        let output = format!("{}\n{}", f.first.output, second.output);
        // With no green there is nothing known to pass: nobody is blamed until something does.
        let proven;
        let green = match f.green {
            Some(green) => green,
            None => match self.prove_base(cfg, v, &f, &command, scope)? {
                Ok(base) => {
                    proven = base;
                    &proven
                }
                Err(why) => return self.block(tip.0, why),
            },
        };
        let green_manifest = self.store.manifest(TxId(green.tx))?;
        let (records, virt) = self.search_chain(green.tx, tip.0, &green_manifest, cfg)?;
        if records.is_empty() {
            return self.open_incident(IncidentSpec {
                reason: "no_baseline",
                tip: tip.0,
                green: Some(green.tx),
                suspects: vec![tip.0],
                responsible: responsible_of(f.tip_rec),
                tests: all_tests,
                output: &second.output,
                runs: 2,
            });
        }
        // Nothing that entered since the green is compiled or run by the battery: the environment did it.
        let mut inert = true;
        for r in &records {
            if !self.cannot_break_the_battery(cfg, v, r)? {
                inert = false;
                break;
            }
        }
        if inert {
            let labels = failure.labels();
            return self.dismiss_failure(
                tip.0,
                &all_tests,
                &labels,
                "ningún cambio desde el verde toca lo que se compila o prueba",
            );
        }
        let paths: Vec<Vec<String>> = records.iter().map(record_paths).collect();
        // The old unique hint of F4 §3.2 still counts as a sign.
        let old_hint = pick_hint(&paths, &output);

        // Which candidates each failure points to (F7 §5), and the groups of failures that can be
        // investigated on their own (F7 §7). Without a narrow command the failures cannot be told apart.
        let items = failure_items(&failure);
        let mut deps_cache: std::collections::HashMap<String, Vec<String>> = Default::default();
        let mut evidence: Vec<Evidence> = Vec::new();
        for item in &items {
            let mut lines = self.line_hits(tip, &records, &paths, &item.locations);
            if let Some(h) = old_hint {
                lines.insert(h);
            }
            let named = strong_suspects(&paths, &item.text);
            if named.len() <= (records.len() / 4).max(8) {
                lines.extend(named);
            }
            let mut deps = BTreeSet::new();
            if v.deps.is_some() {
                for package in &item.packages {
                    let dirs = deps_cache
                        .entry(package.clone())
                        .or_insert_with(|| self.deps_dirs(cfg, v, package))
                        .clone();
                    deps.extend(files_touching(&paths, &dirs));
                }
            }
            evidence.push(Evidence { lines, deps });
        }
        let mut groups: Vec<Vec<usize>> = if narrow.is_some() && items.len() > 1 {
            let sets: Vec<Option<BTreeSet<usize>>> = evidence
                .iter()
                .map(|e| {
                    if !e.lines.is_empty() {
                        Some(e.lines.clone())
                    } else if !e.deps.is_empty() {
                        Some(e.deps.clone())
                    } else {
                        None
                    }
                })
                .collect();
            split_groups(&sets)
        } else {
            vec![(0..items.len()).collect()]
        };
        while groups.len() > MAX_GROUPS {
            let last = groups.pop().unwrap_or_default();
            if let Some(prev) = groups.last_mut() {
                prev.extend(last);
            }
        }
        // One command per group; if one cannot be built the failures are investigated together.
        let mut commands: Vec<(String, &'static str)> = Vec::new();
        if groups.len() > 1 {
            for g in &groups {
                let sub = failure_of(&failure, &items, g);
                match Self::narrow_command(v, f.command, Some(&sub)) {
                    Some(c) => commands.push((c, "narrow")),
                    None => break,
                }
            }
            if commands.len() != groups.len() {
                groups = vec![(0..items.len()).collect()];
                commands.clear();
            }
        }
        if commands.is_empty() {
            commands.push((command.clone(), scope));
        }
        let mut runs_spent = 2u64;
        for (g, (command, scope)) in groups.iter().zip(&commands) {
            let mut lines = BTreeSet::new();
            let mut deps = BTreeSet::new();
            let mut texts = String::new();
            let mut names: Vec<String> = Vec::new();
            for &i in g {
                lines.extend(evidence[i].lines.iter().copied());
                deps.extend(evidence[i].deps.iter().copied());
                texts.push_str(&items[i].text);
                names.extend(items[i].labels.iter().cloned());
            }
            let tests: Vec<String> = if names.is_empty() {
                all_tests.clone()
            } else {
                names.into_iter().take(TESTS_KEEP).collect()
            };
            let out_text = if texts.trim().is_empty() {
                output.clone()
            } else {
                format!("{texts}\n{}", second.output)
            };
            // The names this group failed with on the tip; empty (any failure counts) when they are
            // not all known.
            let mut tip_tests: HashSet<String> = g
                .iter()
                .filter_map(|&i| items[i].test)
                .map(|t| failure.tests[t].id.name.clone())
                .collect();
            if failure.tests.is_empty() {
                tip_tests.extend(failing_tests(&output));
            }
            if failure.overflow {
                tip_tests.clear();
            }
            self.search_group(
                cfg,
                v,
                &Round {
                    f: &f,
                    green,
                    green_manifest: &green_manifest,
                    records: &records,
                    virt: &virt,
                    second_output: &second.output,
                    command: command.clone(),
                    scope,
                    tests,
                    output: out_text,
                    lines,
                    deps,
                    tip_tests,
                    runs_so_far: runs_spent,
                },
            )?;
            runs_spent = 2;
        }
        Ok(())
    }

    /// Candidates (1-based positions in `records`) that introduced one of the lines `locations` name.
    fn line_hits(
        &self,
        tip: TxId,
        records: &[TxRecord],
        paths: &[Vec<String>],
        locations: &[Location],
    ) -> BTreeSet<usize> {
        let all: Vec<&str> = paths.iter().flatten().map(String::as_str).collect();
        let mut hits = BTreeSet::new();
        for l in locations {
            let Some(rel) = resolve_file(&l.file, &l.package, &all) else {
                continue;
            };
            let Ok(rel) = RelPath::new(&rel) else {
                continue;
            };
            if let Some(tx) = self.line_origin(&rel, tip, l.line)
                && let Some(pos) = records.iter().position(|r| r.id.0 == tx)
            {
                hits.insert(pos + 1);
            }
        }
        hits
    }

    /// The tree of the candidates laid out in `order` (1-based), each redone on top of the green;
    /// `None` when they do not merge cleanly in that order.
    #[allow(clippy::type_complexity)]
    fn permuted_chain(
        &self,
        cfg: &Arc<ProjectConfig>,
        green_manifest: &Manifest,
        records: &[TxRecord],
        order: &[usize],
    ) -> Result<Option<(Vec<TxRecord>, Vec<(Manifest, Manifest)>)>> {
        let kit = MergeKit::new(&self.store, cfg)?;
        let mut kept = Vec::new();
        let mut virt = Vec::new();
        let mut current = green_manifest.clone();
        for &o in order {
            let r = &records[o - 1];
            let before = self.store.manifest(TxId(r.id.0 - 1))?;
            let after = self.store.manifest(r.id)?;
            let redo = jig_heal::redo_change(&before, &after, &current, &kit.merger());
            if !redo.conflicts.is_empty() || !redo.regenerate.is_empty() {
                return Ok(None);
            }
            virt.push((current.clone(), redo.tree.clone()));
            current = redo.tree;
            kept.push(r.clone());
        }
        Ok(Some((kept, virt)))
    }

    /// The search, the decision and the reversion or incident for one group of failures.
    #[allow(clippy::type_complexity)]
    fn search_group(&self, cfg: &Arc<ProjectConfig>, v: &Verify, r: &Round<'_>) -> Result<()> {
        let f = r.f;
        let tip = f.tip_rec.id;
        let green = r.green;
        let n = r.records.len();
        // Likely candidates last, group boundaries probed first; kept only when the new order still
        // gives the tip's own tree.
        let lay = layout(n, &r.lines, &r.deps);
        let identity: Vec<usize> = (1..=n).collect();
        let mut permuted = None;
        if lay.order != identity
            && let Some((recs, vt)) =
                self.permuted_chain(cfg, r.green_manifest, r.records, &lay.order)?
            && vt.last().map(|x| &x.1) == r.virt.last().map(|x| &x.1)
        {
            permuted = Some((recs, vt));
        }
        let (records, virt, probes, hint): (
            &[TxRecord],
            &[(Manifest, Manifest)],
            Vec<usize>,
            Option<usize>,
        ) = match &permuted {
            Some((recs, vt)) => (
                recs,
                vt,
                lay.probes.clone(),
                (!r.lines.is_empty()).then_some(n),
            ),
            None => {
                let paths: Vec<Vec<String>> = r.records.iter().map(record_paths).collect();
                let h = pick_hint(&paths, &r.output);
                (
                    r.records,
                    r.virt,
                    h.map(|h| vec![h - 1, h]).unwrap_or_default(),
                    h,
                )
            }
        };
        let paths: Vec<Vec<String>> = records.iter().map(record_paths).collect();
        self.set_running("search", tip.0, r.runs_so_far);
        let kit = MergeKit::new(&self.store, cfg)?;
        let mut world = Probing {
            p: self,
            cfg,
            v,
            kit: &kit,
            command: r.command.clone(),
            whole: f.command.to_string(),
            why: "búsqueda",
            env: f.env.to_string(),
            scope: r.scope,
            tip_tx: tip.0,
            records,
            virt,
            green_manifest: r.green_manifest.clone(),
            left: v.max_search_runs,
            runs: 0,
            pass: HashSet::from([green.manifest]),
            ran: HashSet::new(),
            failed: HashSet::new(),
            error: None,
            tested: None,
            by_hand: None,
            last_tree: None,
            tip_tests: &r.tip_tests,
            others: BTreeSet::new(),
        };
        crash_point("search_start");
        let outcome = investigate_with(&mut world, n, &probes, hint);
        if let Some(e) = world.error.take() {
            return Err(e);
        }
        let tested = world.tested.take();
        let by_hand = world.by_hand.take();
        // A change somebody already reverted is not what breaks the tip: the search goes again
        // without it and its revert.
        let blamed = match &outcome.decision {
            Decision::Revert { culprit } => *culprit,
            Decision::Incident { responsible, .. } => *responsible,
        };
        let blamed = records[blamed - 1].id.0;
        let in_force = self.reverts_in_force()?;
        if let Some((revert, _)) = in_force.iter().find(|(_, of)| *of == blamed) {
            let order: Vec<usize> = (1..=n)
                .filter(|i| ![blamed, *revert].contains(&r.records[i - 1].id.0))
                .collect();
            if !order.is_empty()
                && order.len() < n
                && let Some((recs, vt)) =
                    self.permuted_chain(cfg, r.green_manifest, r.records, &order)?
            {
                return self.search_group(
                    cfg,
                    v,
                    &Round {
                        records: &recs,
                        virt: &vt,
                        command: r.command.clone(),
                        tests: r.tests.clone(),
                        output: r.output.clone(),
                        lines: BTreeSet::new(),
                        deps: BTreeSet::new(),
                        tip_tests: r.tip_tests.clone(),
                        runs_so_far: r.runs_so_far + outcome.runs as u64,
                        ..*r
                    },
                );
            }
        }
        // Before blaming anybody: the failing tests must still pass on the last green. With one candidate
        // the search has just run it (the tree without the culprit is the green); with more, it is one
        // more run when the failing tests can be run alone. Only for tests that fail while running: a
        // build that is broken on the tip is not "also broken" because some test fails on the green.
        let static_failure = !static_error_files(&f.first.output).is_empty();
        let green_fails = !static_failure
            && match &outcome.decision {
                Decision::Revert { .. } if n > 1 && r.scope == "narrow" => {
                    matches!(world.repeat_prefix(0), Probe::Fail { .. })
                }
                Decision::Incident {
                    reason: Reason::MultipleCulprits,
                    ..
                } => n == 1,
                _ => false,
            };
        if let Some(e) = world.error.take() {
            return Err(e);
        }
        // Tests that failed in some run of the search but not on the tip: noted as unstable.
        if !world.others.is_empty() {
            let others: Vec<String> = std::mem::take(&mut world.others).into_iter().collect();
            self.dismiss_failure(
                tip.0,
                &others,
                &others,
                "fallaron en la búsqueda pruebas distintas de las de la punta",
            )?;
        }
        let runs = r.runs_so_far + outcome.runs as u64;
        let abs = |k: usize| records[k - 1].id.0;
        let all_tests = r.tests.clone();
        let output = r.output.as_str();
        let second_out = r.second_output;
        if green_fails {
            return self.dismiss_failure(
                tip.0,
                &all_tests,
                &all_tests,
                "las pruebas también fallan sobre el último verde",
            );
        }
        match outcome.decision {
            Decision::Revert { culprit } => {
                let culprit_rec = &records[culprit - 1];
                if self.cannot_break_the_battery(cfg, v, culprit_rec)? {
                    return self.dismiss_failure(
                        tip.0,
                        &all_tests,
                        &all_tests,
                        "el candidato no toca nada de lo que se compila o prueba",
                    );
                }
                let revertible = may_revert(culprit_rec);
                let rules_only = only_rules(culprit_rec);
                if rules_only {
                    self.hold_rules_change(culprit_rec, tip.0, &all_tests, second_out)?;
                }
                if rules_only || !v.auto_revert || !revertible {
                    return self.open_or_merge(IncidentSpec {
                        reason: if rules_only {
                            "culprit_only_rules"
                        } else if v.auto_revert {
                            "culprit_not_revertible"
                        } else {
                            "auto_revert_off"
                        },
                        tip: tip.0,
                        green: Some(green.tx),
                        suspects: vec![abs(culprit)],
                        responsible: responsible_of(culprit_rec),
                        tests: all_tests,
                        output: second_out,
                        runs,
                    });
                }
                self.set_running("revert", tip.0, runs);
                let before = self.store.manifest(TxId(abs(culprit) - 1))?;
                let after = self.store.manifest(TxId(abs(culprit)))?;
                let verdict = self.revert(
                    cfg,
                    &Reverting {
                        culprit: culprit_rec,
                        before: &before,
                        after: &after,
                        tested,
                        tests: &all_tests,
                        output: second_out,
                        runs,
                        search_runs: outcome.runs as u64,
                        detected_ms: f.detected_ms,
                    },
                )?;
                match verdict {
                    Reverted::Done | Reverted::Held => Ok(()),
                    Reverted::Frozen(why) => self.open_or_merge(IncidentSpec {
                        reason: "frozen",
                        tip: tip.0,
                        green: Some(green.tx),
                        suspects: vec![abs(culprit)],
                        responsible: responsible_of(culprit_rec),
                        tests: all_tests,
                        output: &format!("{second_out}\n[{why}]"),
                        runs,
                    }),
                    Reverted::Unclean(why) => self.open_or_merge(IncidentSpec {
                        reason: "revert_not_clean",
                        tip: tip.0,
                        green: Some(green.tx),
                        suspects: vec![abs(culprit)],
                        responsible: responsible_of(culprit_rec),
                        tests: all_tests,
                        output: &format!("{second_out}\n[no se pudo deshacer limpio: {why}]"),
                        runs,
                    }),
                    Reverted::NeedsRegeneration(why) => self.open_or_merge(IncidentSpec {
                        reason: "revert_needs_regeneration",
                        tip: tip.0,
                        green: Some(green.tx),
                        suspects: vec![abs(culprit)],
                        responsible: responsible_of(culprit_rec),
                        tests: all_tests,
                        output: &format!("{second_out}\n[{why}]"),
                        runs,
                    }),
                    Reverted::TipMoving => self.open_or_merge(IncidentSpec {
                        reason: "tip_moving",
                        tip: tip.0,
                        green: Some(green.tx),
                        suspects: vec![abs(culprit)],
                        responsible: responsible_of(culprit_rec),
                        tests: all_tests,
                        output: second_out,
                        runs,
                    }),
                }
            }
            Decision::Incident {
                reason,
                suspects,
                responsible,
            } => {
                let label = match reason {
                    Reason::MultipleCulprits => "multiple_culprits",
                    Reason::SearchExhausted => "search_exhausted",
                    Reason::RevertNotClean if by_hand.is_some() => "revert_needs_regeneration",
                    Reason::RevertNotClean => "revert_not_clean",
                    Reason::UnstableFailure => "unstable_failure",
                    Reason::NoSignal => "no_signal",
                    Reason::Interaction => "interaction",
                };
                if matches!(reason, Reason::Interaction) {
                    self.update_state(|s| s.stats.interactions += 1)?;
                }
                // With several culprits the window runs from the first one to the tip: the changes the
                // output names come first, so the later culprits are not cut off by the list's size.
                let suspects = if matches!(reason, Reason::MultipleCulprits) {
                    let named = strong_suspects(&paths, output);
                    let mut ordered: Vec<usize> = suspects
                        .iter()
                        .copied()
                        .filter(|k| named.contains(k))
                        .collect();
                    if !ordered.contains(&responsible) {
                        ordered.insert(0, responsible);
                    }
                    let rest: Vec<usize> = suspects
                        .iter()
                        .copied()
                        .filter(|k| !ordered.contains(k))
                        .collect();
                    ordered.extend(rest);
                    ordered
                } else {
                    suspects
                };
                self.open_or_merge(IncidentSpec {
                    reason: label,
                    tip: tip.0,
                    green: Some(green.tx),
                    suspects: suspects
                        .iter()
                        .take(TESTS_KEEP * 2)
                        .map(|k| abs(*k))
                        .collect(),
                    responsible: responsible_of(&records[responsible - 1]),
                    tests: all_tests,
                    output: &match &by_hand {
                        Some(why) => format!("{second_out}\n[{why}]"),
                        None => second_out.to_string(),
                    },
                    runs,
                })
            }
        }
    }

    /// Opens the incident, or, when an earlier group of this round already opened one, adds this
    /// group's suspects and tests to it (there is only ever one incident, with one responsible).
    fn open_or_merge(&self, spec: IncidentSpec<'_>) -> Result<()> {
        if spec.reason == "no_signal" {
            return self.record_inconclusive(&spec);
        }
        if self.vstate(|s| s.incident.is_some()) {
            self.update_state(|s| {
                if let Some(inc) = &mut s.incident {
                    for t in &spec.suspects {
                        if !inc.suspects.contains(t) && inc.suspects.len() < TESTS_KEEP * 2 {
                            inc.suspects.push(*t);
                        }
                    }
                    for t in &spec.tests {
                        if !inc.tests.contains(t) && inc.tests.len() < TESTS_KEEP {
                            inc.tests.push(t.clone());
                        }
                    }
                    inc.runs += spec.runs;
                }
            })?;
            self.vevent(json!({
                "phase": "incident_merged", "tip": spec.tip, "reason": spec.reason, "suspects": spec.suspects,
            }));
            return Ok(());
        }
        self.open_incident(spec)
    }

    /// The candidates between the green and the tip with what the verifier already reverted (and its
    /// reversions) left out; reverts somebody asked for are changes like any other. For each the tree before and after it in that reduced history.
    /// When the reduced history cannot be rebuilt cleanly the full history is used.
    #[allow(clippy::type_complexity)]
    fn search_chain(
        &self,
        green_tx: u64,
        tip: u64,
        green_manifest: &Manifest,
        cfg: &Arc<ProjectConfig>,
    ) -> Result<(Vec<TxRecord>, Vec<(Manifest, Manifest)>)> {
        let all = self.store.records(green_tx + 1..=tip)?;
        let in_force = self.reverts_in_force()?;
        // The verifier's reversions, and whatever reverts them: not candidates.
        let mut own = HashSet::new();
        let mut skipped = HashSet::new();
        for r in &all {
            let TxKind::Revert { of } = r.kind else {
                continue;
            };
            if r.by_verifier || own.contains(&of.0) {
                own.insert(r.id.0);
                skipped.insert(r.id.0);
            }
            if r.by_verifier && in_force.iter().any(|(revert, _)| *revert == r.id.0) {
                skipped.insert(of.0);
            }
        }
        let kit = MergeKit::new(&self.store, cfg)?;
        let mut kept = Vec::new();
        let mut virt: Vec<(Manifest, Manifest)> = Vec::new();
        let mut current = green_manifest.clone();
        let mut clean = true;
        for r in &all {
            if skipped.contains(&r.id.0) {
                continue;
            }
            let before = self.store.manifest(TxId(r.id.0 - 1))?;
            let after = self.store.manifest(r.id)?;
            let redo = jig_heal::redo_change(&before, &after, &current, &kit.merger());
            if !redo.conflicts.is_empty() || !redo.regenerate.is_empty() {
                clean = false;
                break;
            }
            virt.push((current.clone(), redo.tree.clone()));
            current = redo.tree;
            kept.push(r.clone());
        }
        if clean {
            return Ok((kept, virt));
        }
        // Fallback: every record as it entered.
        let mut virt = Vec::with_capacity(all.len());
        let mut before = green_manifest.clone();
        for r in &all {
            let after = self.store.manifest(r.id)?;
            virt.push((before, after.clone()));
            before = after;
        }
        Ok((all, virt))
    }

    /// A run with no reliable signal (time limit, command not found, killed by a signal): "verification
    /// without a result". It opens no incident, blames nobody and blocks nothing; `@verde` just does not
    /// advance, and the next run or the periodic re-look tries again (contract F9 §2.1).
    fn record_inconclusive(&self, spec: &IncidentSpec<'_>) -> Result<()> {
        let note = Inconclusive {
            tip: spec.tip,
            time_ms: now_ms(),
            runs: spec.runs,
        };
        self.update_state(|s| {
            s.stats.inconclusive += 1;
            s.inconclusive = Some(note);
        })?;
        self.vevent(json!({
            "phase": "inconclusive", "tip": spec.tip, "green": spec.green, "runs": spec.runs,
        }));
        Ok(())
    }

    fn open_incident(&self, spec: IncidentSpec<'_>) -> Result<()> {
        self.cancel_point()?;
        if spec.reason == "no_signal" {
            return self.record_inconclusive(&spec);
        }
        let now = now_ms();
        let record = self.store.record(TxId(spec.responsible.tx))?;
        let summary = summarize(spec.output, &spec.tests);
        let tail = excerpt_of(spec.output);
        let mut id = 0;
        self.update_state(|s| {
            s.next_incident += 1;
            id = s.next_incident;
            s.stats.incidents += 1;
            s.incident = Some(Incident {
                id,
                opened_ms: now,
                reason: spec.reason.to_string(),
                tip: spec.tip,
                green: spec.green,
                suspects: spec.suspects.clone(),
                responsible: spec.responsible.clone(),
                tests: spec.tests.clone(),
                summary: summary.clone(),
                output_tail: tail.clone(),
                runs: spec.runs,
                broken_since_ms: record.time_unix_ms,
                full: self
                    .ext
                    .verify
                    .round_full
                    .load(std::sync::atomic::Ordering::SeqCst),
                revert_tx: None,
            });
        })?;
        // Who is to blame is not in the log once the incident closes: keep it for `stats`.
        crate::stats::note_culprit(self.store.dir(), id, spec.responsible.tx, now);
        self.vevent(json!({
            "phase": "incident", "incident": id, "reason": spec.reason, "tip": spec.tip,
            "responsible": spec.responsible.tx, "suspects": spec.suspects, "runs": spec.runs,
        }));
        Ok(())
    }

    // ---- the reversion ----

    /// Adds the record that undoes `r.culprit` (contract §3.5): one record, entered whole or not at all.
    fn revert(&self, cfg: &Arc<ProjectConfig>, r: &Reverting<'_>) -> Result<Reverted> {
        let culprit = r.culprit.id.0;
        // The verifier has no identity of its own: no freeze window exempts it.
        let _daemon = crate::writer::Writer::default().enter();
        match self.admit_writer() {
            Ok(()) => {}
            Err(e) if e.code == ErrorCode::Forbidden => return Ok(Reverted::Frozen(e.message)),
            Err(e) => return Err(e),
        }
        for _ in 0..REVERT_ATTEMPTS {
            let (tip, tip_manifest, now_cfg) = self.tip_state()?;
            let kit = MergeKit::new(&self.store, &now_cfg)?;
            let (mut tree, regen) =
                match undo_change(r.before, r.after, &tip_manifest, &kit.merger()) {
                    Undo::Tree {
                        tree, regenerate, ..
                    } => (tree, regenerate),
                    Undo::Nothing => {
                        return Ok(Reverted::Unclean(
                            "el tronco ya no contiene el cambio".into(),
                        ));
                    }
                    Undo::Conflicts(list) => {
                        let paths: Vec<&str> =
                            list.iter().take(5).map(|c| c.path.as_str()).collect();
                        return Ok(Reverted::Unclean(format!(
                            "choca con cambios posteriores en {}",
                            paths.join(", ")
                        )));
                    }
                };
            // No runner can regenerate either: it goes back to a person, saying how.
            if !regen.is_empty() && !self.runs_commands() {
                return Ok(Reverted::NeedsRegeneration(
                    crate::rulemerge::revert_by_hand(culprit, &regen),
                ));
            }
            // What was tested is exactly this tree when the tip did not move and nothing regenerates.
            let tested_same = regen.is_empty()
                && r.tested.is_some_and(|(t, h)| {
                    t == tip.0 && self.store.put_manifest(&tree).is_ok_and(|x| x == h)
                });
            if !tested_same {
                let check = now_cfg.commands.check.clone();
                if check.is_some() || !regen.is_empty() {
                    let ex = self.exec_in_verify(
                        cfg,
                        ExecPlan {
                            tree: &tree,
                            regen: &regen,
                            what: What::Check {
                                command: check.as_deref(),
                                timeout: now_cfg.check_timeout(),
                            },
                        },
                    );
                    let ex = match ex {
                        Ok(ex) => ex,
                        Err(e)
                            if matches!(
                                e.code,
                                ErrorCode::CheckFailed | ErrorCode::Unsupported
                            ) =>
                        {
                            return Ok(Reverted::Unclean(format!(
                                "la regeneración falló: {}",
                                e.message
                            )));
                        }
                        Err(e) => return Err(e),
                    };
                    for (path, entry) in &ex.regenerated {
                        match entry {
                            Some(e) => tree.entries.insert(path.clone(), *e),
                            None => tree.entries.remove(path),
                        };
                    }
                    if let Some(out) = &ex.run
                        && !out.success()
                    {
                        return Ok(Reverted::Unclean(format!(
                            "check falló con código {}",
                            out.exit_code
                        )));
                    }
                }
            }
            tree.validate()?;
            // The configuration the reversion leaves must parse and validate like any entering change: a
            // three-way merge of text can break `jig.toml`, and the trunk would then refuse every `land`
            // (review RB8).
            if let Err(e) = validate_config_change(&self.store, &tree, &tip_manifest) {
                return Ok(Reverted::Unclean(format!(
                    "el resultado dejaría un jig.toml inválido: {}",
                    e.message
                )));
            }
            if let Some(doubt) = self.unconfirmed(cfg, r, &tip_manifest, &tree)? {
                self.hold(r, tip.0, doubt)?;
                return Ok(Reverted::Held);
            }
            // From here the reversion makes references (its tree, its report, its record): inside the gate.
            let _gate = self.ext.gate.enter();
            let hash = self.store.put_manifest(&tree)?;
            self.store.sync_blobs()?;
            let revert_tx = TxId(tip.0 + 1);
            let summary = jig_heal::clean_name(&summarize(r.output, r.tests));
            let what = r
                .tests
                .first()
                .map_or_else(|| summary.clone(), Clone::clone);
            let record = TxRecord {
                by_verifier: true,
                id: revert_tx,
                parent: tip,
                manifest: hash,
                changes: diff(&tip_manifest, &tree),
                kind: TxKind::Revert { of: r.culprit.id },
                motive: clip(
                    &format!("revertido: {what} (@{culprit}: {})", r.culprit.motive),
                    MOTIVE_KEEP,
                ),
                task: r.culprit.task.clone(),
                author: Author {
                    agent: "jigd".into(),
                    model: None,
                    human: None,
                    responsible: None,
                },
                folder: None,
                time_unix_ms: now_ms(),
                dossier: Default::default(),
            };
            let failure = cfg
                .verify
                .failure_format
                .as_deref()
                .and_then(|f| jig_heal::Format::parse(f).ok())
                .map(|fmt| super::failure_json(&jig_heal::parse_failure(&fmt, r.output), r.tests))
                .unwrap_or(Value::Null);
            let report = json!({
                "of": culprit,
                "revert": revert_tx.0,
                "failure": failure,
                "author": {
                    "agent": r.culprit.author.agent,
                    "folder": r.culprit.folder,
                    "motive": r.culprit.motive,
                    "task": r.culprit.task,
                },
                "tests": r.tests,
                "output_tail": excerpt_of(r.output),
                "summary": summary,
                "runs": r.runs,
                "culprit_search": r.search_runs > 0,
                "evidence": {
                    "fail_runs": r.runs.min(2),
                    "without_pass": r.tested.is_some(),
                    "without_run_by_server": r.tested.is_some(),
                    "clean": true,
                    "final_tree": if tested_same { "as_tested" } else { "check_only" },
                },
                "landed_ms": r.culprit.time_unix_ms,
                "detected_ms": r.detected_ms,
                "time_ms": record.time_unix_ms,
            });
            self.cancel_point()?;
            state::write_json(
                self.store.dir(),
                &format!("reports/{culprit}.json"),
                &report,
                true,
            )?;
            // The trees that held the culprit are no longer evidence of anything: a receipt that says one
            // passed (a lucky run of an unstable test) must never again stand for a run (contract F12 §1).
            self.taint_trees(culprit, tip.0, &format!("revertido @{culprit}"));
            // A reversion is told to its author only once: nobody reads the notices between the record
            // that shows it and the repair job the notice speaks of.
            let notices = lock(&self.ext.verify.cursor_lock);
            crash_point("revert_before_append");
            {
                let _critical = lock(&self.commit);
                if self.store.tip() != tip {
                    continue;
                }
                self.store.append(&record)?;
            }
            crash_point("revert_after_append");
            let broken = record.time_unix_ms.saturating_sub(r.culprit.time_unix_ms);
            let mut incident = None;
            self.update_state(|s| {
                s.stats.reverts += 1;
                s.stats.ms_broken_total += broken;
                if let Some(inc) = &mut s.incident {
                    inc.revert_tx = Some(revert_tx.0);
                    incident = Some(inc.id);
                }
            })?;
            self.vevent(json!({
                "phase": "revert", "tip": tip.0, "revert_tx": revert_tx.0, "of": culprit,
                "runs": r.runs, "broken_ms": broken, "tests": r.tests, "incident_id": incident,
            }));
            // The repairer (F11) is told after the reversion is in: it never holds the verifier up.
            // There is nothing to redo when what was undone is a revert.
            if r.culprit.kind == TxKind::Land {
                let hooks = &self.ext.hooks.verify;
                hooks.reverted(self, r.culprit, revert_tx.0, r.tests);
            }
            drop(notices);
            self.verify_notify();
            return Ok(Reverted::Done);
        }
        Ok(Reverted::TipMoving)
    }
}

/// Whether the verifier may undo this change.
fn may_revert(r: &TxRecord) -> bool {
    matches!(r.kind, TxKind::Land | TxKind::Revert { .. }) && !r.by_verifier
}

/// Whether all a record changed is `jig.toml`.
fn only_rules(r: &TxRecord) -> bool {
    !r.changes.is_empty() && r.changes.iter().all(|c| c.path.as_str() == CONFIG_FILE)
}

/// The paths a record changed.
fn record_paths(r: &TxRecord) -> Vec<String> {
    r.changes
        .iter()
        .map(|c| c.path.as_str().to_string())
        .collect()
}

/// Keeps `test_history` to the entries that say something and to its size limit.
fn prune_history(h: &mut std::collections::BTreeMap<String, state::TestRecord>) {
    h.retain(|_, r| r.flaky_passes > 0 || r.consecutive > 0);
    while h.len() > state::TEST_HISTORY_KEEP {
        let oldest = h
            .iter()
            .min_by_key(|(_, r)| r.last_ms)
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => h.remove(&k),
            None => break,
        };
    }
}

/// Adds to `into` what `more` names and `into` does not.
pub(super) fn merge_failure(into: &mut Failure, more: Failure) {
    for t in more.tests {
        if !into.tests.iter().any(|x| x.id == t.id) {
            if into.tests.len() >= jig_heal::MAX_TESTS {
                into.overflow = true;
            } else {
                into.tests.push(t);
            }
        }
    }
    for l in more.extra {
        if !into.extra.contains(&l) {
            into.extra.push(l);
        }
    }
    for p in more.failed_packages {
        if !into.failed_packages.contains(&p) {
            if into.failed_packages.len() >= jig_heal::MAX_TESTS {
                into.overflow = true;
            } else {
                into.failed_packages.push(p);
            }
        }
    }
    into.overflow |= more.overflow;
}

/// One failure to investigate: a failed test, or the package-level failures together.
struct Item {
    /// The index in `Failure::tests`, or `None` for the package-level item.
    test: Option<usize>,
    labels: Vec<String>,
    locations: Vec<Location>,
    packages: Vec<String>,
    text: String,
}

fn failure_items(failure: &Failure) -> Vec<Item> {
    let mut items: Vec<Item> = failure
        .tests
        .iter()
        .enumerate()
        .map(|(i, t)| Item {
            test: Some(i),
            labels: vec![t.id.label()],
            locations: t.locations.clone(),
            packages: if t.id.package.is_empty() {
                Vec::new()
            } else {
                vec![t.id.package.clone()]
            },
            text: t.text.clone(),
        })
        .collect();
    if !failure.extra.is_empty() || !failure.failed_packages.is_empty() {
        items.push(Item {
            test: None,
            labels: failure
                .failed_packages
                .iter()
                .map(|p| format!("{p} [paquete]"))
                .collect(),
            locations: failure.extra.clone(),
            packages: failure.failed_packages.clone(),
            text: String::new(),
        });
    }
    if items.is_empty() {
        items.push(Item {
            test: None,
            labels: Vec::new(),
            locations: Vec::new(),
            packages: Vec::new(),
            text: String::new(),
        });
    }
    items
}

/// The part of `failure` the items `group` stand for.
fn failure_of(failure: &Failure, items: &[Item], group: &[usize]) -> Failure {
    let mut out = Failure::default();
    for &i in group {
        match items[i].test {
            Some(t) => out.tests.push(failure.tests[t].clone()),
            None => {
                out.extra.clone_from(&failure.extra);
                out.failed_packages.clone_from(&failure.failed_packages);
            }
        }
    }
    out
}

/// What points to which candidates, for one failure.
struct Evidence {
    lines: BTreeSet<usize>,
    deps: BTreeSet<usize>,
}

/// Everything one group's search needs.
struct Round<'a> {
    f: &'a Failing<'a>,
    green: &'a Green,
    green_manifest: &'a Manifest,
    records: &'a [TxRecord],
    virt: &'a [(Manifest, Manifest)],
    second_output: &'a str,
    command: String,
    scope: &'static str,
    tests: Vec<String>,
    output: String,
    lines: BTreeSet<usize>,
    deps: BTreeSet<usize>,
    tip_tests: HashSet<String>,
    runs_so_far: u64,
}

/// How long a confirmation waits for another executor to take it, at most.
const CLAIM_WAIT: Duration = Duration::from_secs(300);
/// What an answer may take beyond the battery's own limit.
const ANSWER_GRACE: Duration = Duration::from_secs(60);

/// The most groups of independent failures one round investigates.
const MAX_GROUPS: usize = 4;

/// The failing tip a verification found.
struct Failing<'a> {
    info: &'a RoundInfo,
    tip_rec: &'a TxRecord,
    tip_manifest: &'a Manifest,
    green: Option<&'a Green>,
    command: &'a str,
    scope: &'static str,
    first: &'a CommandOutcome,
    first_tests: &'a [String],
    /// When the first run failed (milliseconds since the epoch).
    detected_ms: u64,
    /// The `export`s the first run had (zones, selection): its repeat gets them too.
    env: &'a str,
}

struct IncidentSpec<'a> {
    reason: &'static str,
    tip: u64,
    green: Option<u64>,
    suspects: Vec<u64>,
    responsible: Responsible,
    tests: Vec<String>,
    output: &'a str,
    runs: u64,
}

struct Reverting<'a> {
    culprit: &'a TxRecord,
    before: &'a Manifest,
    after: &'a Manifest,
    /// `(tip, manifest hash)` of the tree whose battery passed without the culprit.
    tested: Option<(u64, Hash)>,
    tests: &'a [String],
    output: &'a str,
    runs: u64,
    search_runs: u64,
    detected_ms: u64,
}

/// Why a revert is not confirmed, and the runners that cannot clear the suspicion.
struct Doubt {
    said: Vec<String>,
    barred: Vec<String>,
}

enum Reverted {
    Done,
    Unclean(String),
    /// Undoing it needs files regenerated, and this server runs no command.
    NeedsRegeneration(String),
    TipMoving,
    /// A freeze window keeps the trunk as it is.
    Frozen(String),
    /// No second executor confirms the evidence: recorded as a suspicion.
    Held,
}

/// The data of an `incident_closed` event: who or what closed it and everything the closed incident keeps.
fn closed_event(e: &Value, by: &str, value: &Value) -> Value {
    let mut data = json!({"incident": e["incident"], by: value});
    let record = &e["record"];
    for key in [
        "reason",
        "opened_ms",
        "closed_ms",
        "tip",
        "green",
        "suspects",
        "responsible",
        "tests",
        "summary",
        "revert_tx",
    ] {
        data[key] = record[key].clone();
    }
    data
}

/// What a report keeps of a run's output: the stretch of the failure and the last lines (`OUTPUT_KEEP` bytes).
pub(super) fn excerpt_of(output: &str) -> String {
    crate::capture::excerpt(output, OUTPUT_KEEP)
}

/// The search's view of the project: real battery runs, receipts and three-way reversions.
struct Probing<'a> {
    p: &'a Project,
    cfg: &'a Arc<ProjectConfig>,
    v: &'a Verify,
    kit: &'a MergeKit<'a>,
    command: String,
    /// The command that failed on the tip, when `command` is only what failed.
    whole: String,
    /// What the run being asked for is for, as `jig verify` shows it.
    why: &'static str,
    /// The `export`s of the failing run (zones, selection): every probe gets them.
    env: String,
    scope: &'static str,
    tip_tx: u64,
    /// The candidates: the records after the green that were not reverted, and not the reversions.
    records: &'a [TxRecord],
    /// For each candidate, the tree before and after it with the reverted changes left out.
    virt: &'a [(Manifest, Manifest)],
    green_manifest: Manifest,
    left: usize,
    runs: usize,
    /// Trees known to pass.
    pass: HashSet<Hash>,
    /// Trees that passed in a run made during this very search (the server saw it).
    ran: HashSet<Hash>,
    /// Trees that failed in this search.
    failed: HashSet<Hash>,
    error: Option<JigError>,
    /// Why the tree without the culprit could not be built here: it needs regenerating.
    by_hand: Option<String>,
    /// The tree that passed without the culprit: `(tip, hash)`.
    tested: Option<(u64, Hash)>,
    /// The hash of the tree the last `run_tree` decided on.
    last_tree: Option<Hash>,
    /// The names of the tests that failed on the tip.
    tip_tests: &'a HashSet<String>,
    /// Tests that failed in a run of this search and are none of `tip_tests`.
    others: BTreeSet<String>,
}

/// What an earlier result may answer in place of a run.
#[derive(Clone, Copy)]
enum Reuse {
    /// Trees known to pass, and the verifier's own receipts.
    Anything,
    /// Only a run made during this search.
    ThisSearch,
    /// Nothing: run it.
    Nothing,
}

impl Probing<'_> {
    fn manifest_of(&self, k: usize) -> Result<Manifest> {
        if k == 0 {
            Ok(self.green_manifest.clone())
        } else {
            Ok(self.virt[k - 1].1.clone())
        }
    }

    // lang:begin
    /// Runs (or recalls) the battery on `tree`; `reuse` says what earlier results may answer for it.
    fn run_tree(&mut self, tree: &Manifest, regen: &[RegenRequest], reuse: Reuse) -> Result<Probe> {
        let known = if regen.is_empty() {
            Some(self.p.store.put_manifest(tree)?)
        } else {
            None
        };
        self.last_tree = known;
        if let Some(hash) = known {
            match reuse {
                Reuse::Anything => {
                    if self.pass.contains(&hash) {
                        return Ok(Probe::Pass { ran: false });
                    }
                    if self.p.green_receipt(&hash, &self.command).is_some() {
                        self.pass.insert(hash);
                        return Ok(Probe::Pass { ran: false });
                    }
                }
                // The proof that "without the culprit it passes" must be a run the server made now:
                // a green of another scope, another day or another environment is not that proof
                // (review RB9).
                Reuse::ThisSearch => {
                    if self.ran.contains(&hash) {
                        return Ok(Probe::Pass { ran: false });
                    }
                }
                Reuse::Nothing => {}
            }
            if !matches!(reuse, Reuse::Nothing) && self.failed.contains(&hash) {
                return Ok(Probe::Fail { ran: false });
            }
        }
        if self.left == 0 {
            return Ok(Probe::OutOfBudget);
        }
        self.left -= 1;
        self.runs += 1;
        self.p
            .set_running("search", self.tip_tx, self.runs as u64 + 2);
        let mut command = self.command.clone();
        let mut scope = self.scope;
        let (ex, out, missing) = loop {
            // The same `export`s the failing run had (zones, JIG_TOUCHED...): the search repeats that
            // run on earlier trees, so the command must see what it saw (contract F12.1).
            let line = format!("{}{}", self.env, command);
            let mut ex = self.p.exec_in_verify(
                self.cfg,
                ExecPlan {
                    tree,
                    regen,
                    what: What::Command {
                        command: &line,
                        timeout: self.v.timeout,
                        scope,
                    },
                },
            )?;
            let out = ex.run.take().ok_or_else(|| {
                JigError::internal(tr!(es: "la corrida no corrió", en: "the run did not happen"))
            })?;
            self.p.note_step(self.why, scope, &out);
            let missing = scope == "narrow"
                && !out.success()
                && self
                    .v
                    .format
                    .as_ref()
                    .is_some_and(|f| nothing_to_run(f, &out.output));
            // A test this tree does not have can stop the others from running: with several, the
            // whole battery says.
            if missing && self.tip_tests.len() > 1 {
                command = self.whole.clone();
                scope = "full";
                continue;
            }
            break (ex, out, missing);
        };
        let mut final_tree = tree.clone();
        for (path, entry) in &ex.regenerated {
            match entry {
                Some(e) => final_tree.entries.insert(path.clone(), *e),
                None => final_tree.entries.remove(path),
            };
        }
        let hash = self.p.store.put_manifest(&final_tree)?;
        self.p.store.sync_blobs()?;
        self.last_tree = Some(hash);
        let tip = self.tip_tx;
        self.p.record_run(&hash, &command, scope, &out, tip, true)?;
        if out.success() {
            self.pass.insert(hash);
            self.ran.insert(hash);
            Ok(Probe::Pass { ran: true })
        } else if no_signal(&out) {
            Ok(Probe::NoSignal)
        } else if missing || self.only_other_tests(&out.output) {
            // The tests of the tip did not fail here: for this search the tree passes.
            self.pass.insert(hash);
            self.ran.insert(hash);
            Ok(Probe::Pass { ran: true })
        } else {
            self.failed.insert(hash);
            Ok(Probe::Fail { ran: true })
        }
    }
    // lang:end

    /// Whether a red run names failed tests and none of them failed on the tip; they are kept in
    /// `others`. A run that names no test (a broken build, a crash) is a failure like any other.
    fn only_other_tests(&mut self, output: &str) -> bool {
        if self.tip_tests.is_empty() {
            return false;
        }
        let parsed = self
            .v
            .format
            .as_ref()
            .map(|fm| parse_failure(fm, output))
            .unwrap_or_default();
        // (name to compare with the tip's, label of the history)
        let failed: Vec<(String, String)> = if parsed.tests.is_empty() {
            failing_tests(output)
                .into_iter()
                .map(|t| (t.clone(), t))
                .collect()
        } else {
            parsed
                .tests
                .iter()
                .map(|t| (t.id.name.clone(), t.id.label()))
                .collect()
        };
        if failed.is_empty() || failed.iter().any(|(n, _)| self.tip_tests.contains(n)) {
            return false;
        }
        self.others
            .extend(failed.into_iter().map(|(_, label)| label));
        true
    }

    fn guard(&mut self, result: Result<Probe>) -> Probe {
        match result {
            Ok(p) => p,
            Err(e) => {
                self.error = Some(e);
                Probe::OutOfBudget
            }
        }
    }
}

impl World for Probing<'_> {
    fn prefix(&mut self, k: usize) -> Probe {
        self.why = "búsqueda";
        let result = self
            .manifest_of(k)
            .and_then(|m| self.run_tree(&m, &[], Reuse::Anything));
        self.guard(result)
    }

    fn repeat_prefix(&mut self, k: usize) -> Probe {
        self.why = if k == 0 {
            "sobre el último verde"
        } else {
            "repetir el primero que falla"
        };
        let result = self
            .manifest_of(k)
            .and_then(|m| self.run_tree(&m, &[], Reuse::Nothing));
        self.guard(result)
    }

    fn only(&mut self, set: &[usize]) -> Option<Probe> {
        let mut current = self.green_manifest.clone();
        for &k in set {
            let r = &self.records[k - 1];
            let before = self.p.store.manifest(TxId(r.id.0 - 1)).ok()?;
            let after = self.p.store.manifest(r.id).ok()?;
            let redo = jig_heal::redo_change(&before, &after, &current, &self.kit.merger());
            if !redo.conflicts.is_empty() || !redo.regenerate.is_empty() {
                return None;
            }
            current = redo.tree;
        }
        self.why = "el culpable con solo parte de lo anterior";
        let result = self.run_tree(&current, &[], Reuse::Anything);
        Some(self.guard(result))
    }

    fn without(&mut self, c: usize) -> Without {
        self.why = "sin el culpable";
        let n = self.records.len();
        let probe = if c == n {
            self.manifest_of(n - 1)
                .and_then(|m| self.run_tree(&m, &[], Reuse::ThisSearch))
        } else {
            let (before, after) = &self.virt[c - 1];
            match undo_change(before, after, &self.virt[n - 1].1, &self.kit.merger()) {
                Undo::Tree {
                    tree, regenerate, ..
                } => {
                    if !regenerate.is_empty() && !self.p.runs_commands() {
                        self.by_hand = Some(crate::rulemerge::revert_by_hand(
                            self.records[c - 1].id.0,
                            &regenerate,
                        ));
                        return Without::Unclean;
                    }
                    self.run_tree(&tree, &regenerate, Reuse::ThisSearch)
                }
                Undo::Nothing | Undo::Conflicts(_) => return Without::Unclean,
            }
        };
        // A regeneration that fails means the revert cannot be built cleanly.
        match probe {
            Err(e) if e.code == ErrorCode::CheckFailed => Without::Unclean,
            other => {
                let verdict = self.guard(other);
                if matches!(verdict, Probe::Pass { .. }) {
                    self.tested = self.last_tree.map(|h| (self.tip_tx, h));
                }
                Without::Probe(verdict)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_line_a_client_decides_on_has_its_code() {
        let said = [
            "r1: árbol abc pasa".to_string(),
            format!("r2{NOT_CONFIRMED}el árbol con el cambio pasa"),
            SAME_RESPONSIBLE.to_string(),
            CONFIG_ONLY.to_string(),
            "nadie más puede confirmar el árbol sin el cambio".to_string(),
        ];
        assert_eq!(
            said_codes(&said),
            json!([
                null,
                "not_confirmed",
                "same_responsible",
                "config_only",
                null
            ])
        );
    }

    #[test]
    fn only_scheduling_keys_of_the_verify_table_leave_the_battery_alone() {
        let base = "[commands]\ntest = \"t\"\n[verify]\nmode = \"manual\"\ncommand = \"c\"\n";
        let idle = base.replace("manual", "idle");
        assert!(super::same_battery(base, &idle));
        assert!(!super::same_battery(
            base,
            &base.replace("command = \"c\"", "command = \"d\"")
        ));
        assert!(!super::same_battery(base, &base.replace("\"t\"", "\"u\"")));
        assert!(!super::same_battery(base, "not toml ["));
    }

    #[test]
    fn the_machine_is_quiet_only_without_lands_and_below_the_load_threshold() {
        assert!(machine_quiet(false, Some((0.5, 0.5)), 2.0));
        assert!(
            !machine_quiet(true, Some((0.1, 0.1)), 2.0),
            "a land in progress"
        );
        assert!(
            !machine_quiet(false, Some((2.0, 0.1)), 2.0),
            "the threshold is exclusive"
        );
        assert!(!machine_quiet(false, Some((7.0, 7.0)), 2.0));
        assert!(
            !machine_quiet(false, Some((0.4, 9.0)), 2.0),
            "a calm last minute after a heavy five is not quiet"
        );
        assert!(!machine_quiet(false, Some((9.0, 0.4)), 2.0));
        assert!(
            machine_quiet(false, None, 2.0),
            "no reading: do not starve the verifier"
        );
    }

    fn shell(command: &str) -> Load {
        let dir = std::env::temp_dir();
        busy_verdict(crate::run::run_shell(&crate::run::RunSpec {
            permit: crate::run::ExecPermit::grant(),
            command,
            dir: &dir,
            env: &[],
            passthrough: &[],
            timeout: Some(Duration::from_secs(5)),
            pid_dir: None,
            cancel: None,
        }))
    }

    #[test]
    fn the_projects_busy_command_says_busy_with_zero_and_free_with_another_code() {
        assert_eq!(shell("exit 0"), Load::Occupied);
        assert_eq!(shell("exit 1"), Load::Free);
        assert_eq!(shell("exit 3"), Load::Free);
        // Could not be run: free, with a note.
        assert!(matches!(shell("exit 127"), Load::Failed(_)));
        assert!(matches!(shell("exit 126"), Load::Failed(_)));
        assert!(matches!(shell("no-such-command-jig-f9"), Load::Failed(_)));
        assert!(matches!(
            busy_verdict(Err(jig_types::JigError::internal("boom"))),
            Load::Failed(_)
        ));
        let timed = CommandOutcome {
            exit_code: 0,
            output: String::new(),
            duration_ms: 10_000,
            timed_out: true,
        };
        assert!(
            matches!(busy_verdict(Ok(timed)), Load::Failed(_)),
            "a busy command that hangs is a failure, not busy"
        );
    }

    #[test]
    fn the_wait_after_errors_doubles_and_stops_at_the_cap() {
        let waits: Vec<u64> = (1..=12).map(|n| error_wait(n).as_secs()).collect();
        assert_eq!(&waits[..5], &[2, 4, 8, 16, 32]);
        assert!(waits.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(waits[11], 600);
        assert_eq!(error_wait(u32::MAX).as_secs(), 600);
    }

    fn outcome(exit_code: i32, timed_out: bool) -> CommandOutcome {
        CommandOutcome {
            exit_code,
            output: String::new(),
            duration_ms: 1,
            timed_out,
        }
    }

    #[test]
    fn only_the_environment_says_nothing_about_the_code() {
        assert!(no_signal(&outcome(-1, false)));
        assert!(no_signal(&outcome(0, true)));
        assert!(no_signal(&outcome(127, false)));
        assert!(no_signal(&outcome(126, false)));
        assert!(no_signal(&outcome(137, false)));
        assert!(!no_signal(&outcome(1, false)));
        assert!(!no_signal(&outcome(101, false)));
        assert!(!no_signal(&outcome(0, false)));
    }
}
