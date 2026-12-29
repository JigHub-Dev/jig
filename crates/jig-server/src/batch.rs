//! Batch entry (contract F2 §B): the `land`s that wait together are joined onto the tip in a
//! folder of their own, one `check` covers them all, and they enter with consecutive numbers.
//!
//! There is no worker thread. The first `land` that finds no batch running becomes the leader: it
//! runs the batch and then hands the lead to the oldest `land` still waiting (a message on its
//! channel), so every thread answers its own request as soon as its batch is done and nothing but
//! this queue is shared between agents.
//!
//! Before its batch the first leader waits at most `window_ms` for company, but only when there is
//! a sign of any: another `land` in the server (queued, or still taking its folder's photo), or one
//! of someone else that arrived or ended lately (see [`company_horizon`]). A lone `land` does not
//! wait, and neither does one in a project whose batches run nothing (no `check`, no zone command):
//! there the window would only add latency, since lands that arrive while a batch runs join the next.

// lang:file

use jig_types::lang::Text;
use jig_types::{msg, tr};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use jig_core::{
    BatchInput, BatchOps, FileConflict, PlannedMember, RegenRequest, Rejection, diff, merge_files,
    plan_batch, settle,
};
use jig_types::{
    Author, Change, Dossier, Entry, ErrorCode, FolderId, Hash, JigError, Manifest, RelPath, TxId,
    TxKind, TxRecord,
};
use serde_json::{Value, json};

use crate::config::{ProjectConfig, Zone};
use crate::land::validate_config_change;
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::rulemerge::{MergeKit, draft_config, joined_list, renumbered_list};
use crate::run::CommandOutcome;
use crate::util::{Result, busy, change_summary, lock, now_ms};

/// Identifier of the batch folder's card. It starts with `_`, which no listing shows.
pub(crate) const BATCH_ID: &str = "_batch";
/// Name of the batch folder inside the project's folders root.
/// What an agent does after `land`: the folder stays busy until it says it is done (F9).
const NEXT_STEP: Text = msg!(
    es: "¿Terminaste la tarea? Ejecuta jig release (jig land no libera tu carpeta). ¿Sigues? Sigue editando y entra con jig land.",
    en: "Task done? Run jig release (jig land does not release your folder). Still going? Keep editing and land with jig land."
);

pub(crate) const BATCH_DIR: &str = ".batch";
/// How many paths or entries a report lists.
pub(crate) const LIST_CAP: usize = 30;
/// How many other changes of the batch a response names.
const WITH_CAP: usize = 32;
/// How many paths one overlap entry lists.
const OVERLAP_PATHS: usize = 12;

/// A group id no other group of this process has.
pub(crate) fn next_group() -> u64 {
    use std::sync::atomic::AtomicU64;
    static GROUPS: AtomicU64 = AtomicU64::new(1);
    GROUPS.fetch_add(1, Ordering::Relaxed)
}

/// Lands made ready one after another, each on the one before, to be queued together.
#[derive(Default)]
pub(crate) struct Group {
    /// `None` for a single land, which goes as any other.
    pub id: Option<u64>,
    pub jobs: Vec<(Job, Receiver<Msg>)>,
    /// Keeps `gc` off what the jobs name until they are queued.
    pub pins: Vec<crate::gc::Pinned>,
}

/// A `land` waiting to enter: everything the batch needs from the folder, taken while its thread
/// holds the folder lock.
#[derive(Debug)]
pub(crate) struct Job {
    pub request_id: String,
    pub folder: String,
    /// Hash of the folder's photo (kept in the ledger so a retry can finish writing the folder).
    pub photo_hash: Hash,
    /// Shared with whoever else holds that tree: a `land` copies only the one it changes.
    pub base: Arc<Manifest>,
    pub photo: Arc<Manifest>,
    pub base_tx: u64,
    /// The paths of the folder's draft.
    pub mine: BTreeSet<RelPath>,
    /// Paths that must not have changed after the `@N` each is paired with (`if_unchanged_since`).
    pub expect: Vec<(RelPath, u64)>,
    pub motive: String,
    pub task: String,
    pub author: Author,
    /// The person who approved the change (a decision of an approver), when it was held for one.
    /// `author.human` is only what the agent declared and never stands for an approval.
    pub approved_by: Option<String>,
    /// What the agent declared for the card: notes, links, its own `jig test` receipt.
    pub dossier: Dossier,
    /// Jobs of one group enter together, as consecutive changes of one batch of their own, or none
    /// does (a `graft` of a range).
    pub group: Option<u64>,
    /// A `graft` without folder: whether what entered is exactly the change of the origin is judged
    /// against the tree it entered on, and written in its card.
    pub judge_exact: bool,
    /// Who asked, for the append point: the batch may be led by another request's thread.
    pub writer: crate::writer::Writer,
    /// The language who asked wants the verdict in. A batch holds one language only.
    pub lang: jig_types::lang::Lang,
    pub enqueued: Instant,
    pub reply: Sender<Msg>,
}

impl Job {
    /// The contents the batch reads or commits for this job.
    fn contents(&self) -> impl Iterator<Item = Hash> + '_ {
        (self.base.entries.values())
            .chain(self.photo.entries.values())
            .map(|e| e.hash)
            .chain([self.photo_hash])
            .chain(self.dossier.notes)
    }
}

/// What a waiting thread receives.
#[derive(Debug)]
pub(crate) enum Msg {
    /// The verdict on its change.
    Done(Result<Outcome>),
    /// It is next: run the batch that holds its change.
    Lead,
}

/// The verdict on a change that was not refused.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Nothing to enter: the trunk already holds the folder's change.
    Empty,
    /// It entered.
    Landed(Landed),
}

/// A change that is now in the trunk.
#[derive(Debug)]
pub(crate) struct Landed {
    pub tx: u64,
    /// What the folder must hold now: the trunk as of its own `@N`.
    pub after: Arc<Manifest>,
    pub response: Value,
}

/// The queue of the `land`s of one project.
#[derive(Debug, Default)]
pub(crate) struct Batcher {
    state: Mutex<QueueState>,
    wake: Condvar,
    /// The `land`s the server is working on, from before their photo until they are answered.
    coming: AtomicUsize,
    /// What `queue` shows: the batch being entered and the last ones (petition P4.3).
    pub(crate) view: Mutex<crate::queue::QueueView>,
}

#[derive(Debug, Default)]
struct QueueState {
    queue: VecDeque<Job>,
    running: bool,
    /// Who last arrived or ended, and when: the two latest different ones, newest first. Two are
    /// enough to know whether anyone but a given one was here lately.
    recent: [Option<(String, Instant)>; 2],
}

impl QueueState {
    fn note(&mut self, who: &str) {
        if self.recent[0].as_ref().is_none_or(|(last, _)| last != who) {
            self.recent[1] = self.recent[0].take();
        }
        self.recent[0] = Some((who.to_string(), Instant::now()));
    }

    fn other_within(&self, who: &str, window: Duration) -> bool {
        self.recent
            .iter()
            .flatten()
            .any(|(other, at)| other != who && at.elapsed() < window)
    }
}

thread_local! {
    /// Whether the request of this thread is one of [`Batcher::coming`].
    static ANNOUNCED: Cell<bool> = const { Cell::new(false) };
}

/// A `land` the server is working on; see [`Batcher::announce`].
pub(crate) struct Coming<'a>(&'a Batcher);

impl Drop for Coming<'_> {
    fn drop(&mut self) {
        self.0.coming.fetch_sub(1, Ordering::SeqCst);
        ANNOUNCED.set(false);
    }
}

/// How far back somebody else's `land` still announces company: far longer than the window itself,
/// since agents working side by side leave gaps between their lands that are longer than it.
fn company_horizon(window: Duration) -> Duration {
    (window * 20).max(Duration::from_secs(1))
}

/// Who a job is, to tell one lander's own last `land` from somebody else's.
fn lander(job: &Job) -> &str {
    if job.folder.is_empty() {
        &job.author.agent
    } else {
        &job.folder
    }
}

impl Batcher {
    /// Says a `land` is on its way, so a leader that gets to the queue first waits for it.
    pub(crate) fn announce(&self) -> Coming<'_> {
        self.coming.fetch_add(1, Ordering::SeqCst);
        ANNOUNCED.set(true);
        Coming(self)
    }

    /// Whether the leader, whose job heads the queue, has a reason to wait for others.
    fn expects_company(&self, st: &QueueState, window: Duration) -> bool {
        let own = usize::from(ANNOUNCED.get());
        st.queue.len() > 1
            || self.coming.load(Ordering::SeqCst) > own
            || (st.queue.front())
                .is_some_and(|j| st.other_within(lander(j), company_horizon(window)))
    }

    /// Keeps every `land` that arrives in the queue until [`Batcher::release`].
    #[cfg(test)]
    pub(crate) fn hold(&self) {
        lock(&self.state).running = true;
    }

    /// Hands the lead to the oldest `land` that [`Batcher::hold`] kept waiting.
    #[cfg(test)]
    pub(crate) fn release(&self) {
        let st = lock(&self.state);
        let first = st.queue.front().expect("a land waits");
        assert!(first.reply.send(Msg::Lead).is_ok());
    }

    /// Whether a `land` is being entered or waits to be (the quiet-machine test of `mode = "idle"`).
    pub(crate) fn busy(&self) -> bool {
        let st = lock(&self.state);
        st.running || !st.queue.is_empty()
    }

    /// Whether a `land` is under way, from its request on: before it reaches the queue it has the
    /// folder to look at.
    pub(crate) fn landing(&self) -> bool {
        self.coming.load(Ordering::SeqCst) > 0 || self.busy()
    }

    /// Who waits, oldest first: `(folder, agent, model, task, files, paths, ms waited)`.
    pub(crate) fn waiting(&self) -> Vec<crate::queue::Waiting> {
        lock(&self.state)
            .queue
            .iter()
            .map(|j| crate::queue::Waiting {
                folder: j.folder.clone(),
                agent: j.author.agent.clone(),
                model: j.author.model.clone(),
                task: j.task.clone(),
                paths: j.mine.iter().map(|p| p.as_str().to_string()).collect(),
                since_ms: j.enqueued.elapsed().as_millis() as u64,
                responsible: j.author.responsible.clone(),
            })
            .collect()
    }

    /// `(waiting, running, longest wait in ms)`: how many `land`s wait, whether a batch is being
    /// entered, and how long the oldest waiting one has been there (for `jig health`).
    pub(crate) fn depth(&self) -> (usize, bool, u64) {
        let st = lock(&self.state);
        let oldest = st
            .queue
            .iter()
            .map(|j| j.enqueued.elapsed().as_millis() as u64)
            .max()
            .unwrap_or(0);
        (st.queue.len(), st.running, oldest)
    }
}

/// Empties the queue when the leader panics, so nobody waits for a lead that never comes.
struct LeadGuard<'a>(&'a Batcher);

impl Drop for LeadGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut st = lock(&self.0.state);
            st.queue.clear();
            st.running = false;
        }
    }
}

/// How one pass over a batch ended.
enum Pass {
    Done,
    /// The trunk moved under the batch: join the undecided changes again.
    TipMoved,
}

/// The jobs of one batch and which of them already got their answer.
struct Batch<'a> {
    jobs: &'a [Job],
    answered: Vec<bool>,
    /// When the batch started to run.
    opened: Instant,
    /// The id of this batch (`queue`, `show`, `log`).
    id: u64,
    /// How each job ended, for `queue.recent`.
    outcomes: Vec<Option<crate::queue::MemberOutcome>>,
}

impl Batch<'_> {
    fn answer(&mut self, i: usize, verdict: Result<Outcome>) {
        if !self.answered[i] {
            self.answered[i] = true;
            self.outcomes[i] = Some(crate::queue::MemberOutcome::of(&verdict));
            let _ = self.jobs[i].reply.send(Msg::Done(verdict));
        }
    }

    fn undecided(&self) -> Vec<usize> {
        (0..self.jobs.len())
            .filter(|i| !self.answered[*i])
            .collect()
    }
}

/// What the regeneration commands left in the paths they declared (`None`: the path is gone).
pub(crate) type Regenerated = Vec<(RelPath, Option<Entry>)>;

/// A change that joined the batch.
struct Member {
    job: usize,
    planned: PlannedMember,
}

pub(crate) fn check_failure(command: &str, out: &CommandOutcome, limit: Duration) -> JigError {
    let message = if out.timed_out {
        tr!(es: "el comando check superó el límite de {} s y se detuvo", en: "the check command ran past the {} s limit and was stopped",
            limit.as_secs()
        )
    } else {
        tr!(es: "el comando check falló con código {}", en: "the check command failed with code {}", out.exit_code)
    };
    JigError::new(ErrorCode::CheckFailed, message).with_details(json!({
        "gate": "check",
        "timed_out": out.timed_out,
        "command": command,
        "exit_code": out.exit_code,
        "output": out.output,
    }))
}

pub(crate) fn zone_failure(zone: &Zone, command: &str, out: &CommandOutcome) -> JigError {
    let message = if out.timed_out {
        tr!(es: "el comando de la zona «{}» superó el límite de {} s y se detuvo", en: "the command of zone “{}” ran past the {} s limit and was stopped",
            zone.name,
            zone.timeout.as_secs()
        )
    } else {
        tr!(es: "el comando de la zona «{}» falló con código {}", en: "the command of zone “{}” failed with code {}",
            zone.name, out.exit_code
        )
    };
    JigError::new(ErrorCode::CheckFailed, message).with_details(json!({
        "gate": "zone",
        "zone": zone.name,
        "timed_out": out.timed_out,
        "command": command,
        "exit_code": out.exit_code,
        "output": out.output,
    }))
}

/// Why a change entered without `[commands] check` having run; `None` when it did run.
fn check_skipped(gate: &crate::dossier::GateEvidence) -> Option<&'static str> {
    gate.check
        .is_none()
        .then(|| gate.exec_off.unwrap_or("no_check_declared"))
}

/// Copies onto `answer`, which sums up the changes that entered with the answers `landed`, whether
/// all of them were checked and, if not, why not. Answers of nothing that entered say nothing.
pub(crate) fn carry_check(answer: &mut Value, landed: &[Value]) {
    let mut said = landed
        .iter()
        .filter(|r| r["checked"].is_boolean())
        .peekable();
    if said.peek().is_none() {
        return;
    }
    let skipped = said.find(|r| r["checked"] == false);
    answer["checked"] = json!(skipped.is_none());
    if let Some(why) = skipped.map(|r| &r["check_skipped"]) {
        answer["check_skipped"] = why.clone();
    }
}

/// Whether any of `changes` touches a path of `zone`.
fn zone_touched(zone: &Zone, changes: &[Change]) -> bool {
    changes
        .iter()
        .any(|c| zone.globs.iter().any(|g| g.matches(c.path.as_str())))
}

/// One run of the gate: the tree a prefix of the batch leaves, and what has to pass on it.
pub(crate) struct GateRun<'a> {
    pub(crate) cfg: &'a ProjectConfig,
    pub(crate) target: &'a Manifest,
    pub(crate) requests: &'a [RegenRequest],
    pub(crate) check: Option<&'a str>,
    /// The zones with a command that the prefix touches.
    pub(crate) touched: Vec<&'a Zone>,
    /// Out: whether `check` was executed, pass or fail.
    pub(crate) ran_check: &'a mut bool,
    /// Out: what a passing run observed.
    pub(crate) seen: &'a mut crate::dossier::GateEvidence,
}

/// The culprit search over the members of a batch: the real gate, run in the batch folder.
struct Gate<'a, 'b, 'j> {
    p: &'a Project,
    batch: &'b mut Batch<'j>,
    tip_manifest: &'a Manifest,
    cfg: &'a ProjectConfig,
    zones: &'a [Zone],
    kit: &'a MergeKit<'a>,
    members: Vec<Member>,
    /// For a passing prefix, what the regeneration commands left in the paths they declared.
    passed: BTreeMap<usize, Regenerated>,
    /// For a failing prefix, the error of the command that failed.
    failed: BTreeMap<usize, JigError>,
    /// What the passing runs of each prefix observed (`check` and zone commands with their time).
    observed: BTreeMap<usize, crate::dossier::GateEvidence>,
    /// Gate runs spent (what the budget counts).
    runs: usize,
    /// `check` commands actually executed.
    checks: usize,
    /// How many changes the batch had when the search began.
    size: usize,
    /// An error that is not any member's fault (I/O, the batch folder): nothing enters.
    fatal: Option<JigError>,
}

impl Gate<'_, '_, '_> {
    /// Brings the batch folder to the tree of the first `n` members and runs the gate on it.
    /// `Ok(Err(e))` is a failing gate, `Err(e)` a problem of the server itself.
    fn try_run(&mut self, n: usize) -> Result<std::result::Result<Regenerated, JigError>> {
        let target: &Manifest = if n == 0 {
            self.tip_manifest
        } else {
            &self.members[n - 1].planned.after
        };
        let cfg = self.cfg;
        let requests: Vec<RegenRequest> = self.members[..n]
            .iter()
            .flat_map(|m| m.planned.regenerate.iter().cloned())
            .collect();
        let zones = self.zones;
        let touched: Vec<&Zone> = zones
            .iter()
            .filter(|z| {
                z.command.is_some()
                    && self.members[..n]
                        .iter()
                        .any(|m| zone_touched(z, &m.planned.changes))
            })
            .collect();
        let check = cfg.commands.check.clone();
        if requests.is_empty() && check.is_none() && touched.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let mut ran_check = false;
        let mut seen = crate::dossier::GateEvidence::default();
        let verdict = self.p.ext.hooks.gate.run(
            self.p,
            GateRun {
                cfg,
                target,
                requests: &requests,
                check: check.as_deref(),
                touched,
                ran_check: &mut ran_check,
                seen: &mut seen,
            },
        );
        if ran_check {
            self.checks += 1;
        }
        if matches!(verdict, Ok(Ok(_))) {
            self.observed.insert(n, seen);
        }
        verdict
    }

    /// Joins the members after `pos` again onto the list without the culprit; the ones that no
    /// longer join leave the batch and are asked to try again.
    fn replan_tail(&mut self, pos: usize) {
        let tail = self.members.split_off(pos);
        if tail.is_empty() {
            return;
        }
        let prev = match pos.checked_sub(1) {
            Some(i) => &*self.members[i].planned.after,
            None => self.tip_manifest,
        };
        let jobs = self.batch.jobs;
        let inputs: Vec<BatchInput<'_>> = tail
            .iter()
            .map(|m| BatchInput {
                base: &jobs[m.job].base,
                photo: &jobs[m.job].photo,
            })
            .collect();
        let store = &self.p.store;
        let plan = plan_batch(prev, &inputs, &self.kit.merger(), &mut |_, acc, merged| {
            validate_config_change(store, merged, acc)
        });
        for (i, _) in plan.rejected {
            self.batch.answer(
                tail[i].job,
                Err(busy(
                    msg!(es: "el lote cambió al salir el cambio de otra carpeta; vuelve a intentar jig land", en: "the batch changed when another folder’s change left it; try jig land again").get(),
                )
                .with_next("jig land")),
            );
        }
        for planned in plan.members {
            self.members.push(Member {
                job: tail[planned.index].job,
                planned,
            });
        }
    }

    /// The error a culprit gets: the failing command's, with the batch it was found in.
    fn culprit_error(&self, mut error: JigError) -> JigError {
        let gate = error.details["gate"].as_str().map(str::to_string);
        if let Value::Object(map) = &mut error.details {
            if self.size > 1 && map.get("reason").is_none() {
                let reason = if gate.as_deref() == Some("zone") {
                    "zone_failed"
                } else {
                    "batch_culprit"
                };
                map.insert("reason".into(), json!(reason));
            }
            map.insert(
                "batch".into(),
                json!({"size": self.size, "checks": self.checks, "culprit_search": self.runs > 1}),
            );
        }
        error
    }
}

impl BatchOps for Gate<'_, '_, '_> {
    fn members(&self) -> usize {
        self.members.len()
    }

    fn run(&mut self, n: usize) -> bool {
        if self.fatal.is_some() {
            return false;
        }
        self.runs += 1;
        match self.try_run(n) {
            Ok(Ok(regenerated)) => {
                self.passed.insert(n, regenerated);
                true
            }
            Ok(Err(failure)) => {
                self.failed.insert(n, failure);
                false
            }
            Err(e) => {
                self.fatal = Some(e);
                false
            }
        }
    }

    fn remove(&mut self, pos: usize) {
        let culprit = self.members.remove(pos);
        if self.fatal.is_none() {
            let failure = self.failed.remove(&(pos + 1)).unwrap_or_else(|| {
                JigError::internal(msg!(es: "el lote señaló un culpable sin una corrida que fallara", en: "the batch named a culprit without a failed run").get())
            });
            let error = self.culprit_error(failure);
            self.batch.answer(culprit.job, Err(error));
        }
        self.passed.retain(|n, _| *n <= pos);
        self.failed.retain(|n, _| *n <= pos);
        self.replan_tail(pos);
    }
}

impl Project {
    /// Queues a `land` and waits for its verdict, leading the batch when it is its turn.
    pub(crate) fn submit(&self, job: Job, rx: &Receiver<Msg>) -> Result<Outcome> {
        self.submit_held(job, rx, None)
    }

    /// [`Project::submit`] of who already holds, in `held`, what the job names.
    pub(crate) fn submit_held(
        &self,
        job: Job,
        rx: &Receiver<Msg>,
        held: Option<&crate::gc::Pinned>,
    ) -> Result<Outcome> {
        if self.ext.hooks.upstream.written_elsewhere(self) {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                msg!(es: "este proyecto es una copia: su tronco solo lo escribe el servidor", en: "this project is a copy: only the server writes its trunk").get(),
            ));
        }
        let charge = crate::identity_caps::charge(self.base_name(), &[job.mine.len()])?;
        let _pinned = held.is_none().then(|| self.pin(job.contents()));
        let who = json!({
            "folder": job.folder,
            "agent": job.author.agent,
            "model": job.author.model,
            "task": job.task,
        });
        let queued = {
            let mut e = who.clone();
            e["files"] = json!(job.mine.len());
            e["motive"] = json!(crate::dossier::brief(&job.motive));
            e
        };
        let me = lander(&job).to_string();
        let first = {
            let mut st = lock(&self.batcher.state);
            st.note(&me);
            st.queue.push_back(job);
            !std::mem::replace(&mut st.running, true)
        };
        self.emit("land_queued", queued);
        self.batcher.wake.notify_all();
        if first {
            self.lead(true);
        }
        let verdict = self.await_verdict(rx, who);
        lock(&self.batcher.state).note(&me);
        if matches!(verdict, Ok(Outcome::Landed(_))) {
            charge.keep();
        }
        verdict
    }

    /// Queues the jobs of one group together and waits for the verdict of each, in order. They share
    /// a `group`, so the batch that takes them holds nothing else.
    pub(crate) fn submit_group(&self, jobs: Vec<(Job, Receiver<Msg>)>) -> Vec<Result<Outcome>> {
        let files: Vec<usize> = jobs.iter().map(|(job, _)| job.mine.len()).collect();
        let charge = match crate::identity_caps::charge(self.base_name(), &files) {
            Ok(charge) => charge,
            Err(e) => return vec![Err(e)],
        };
        let _pinned = self.pin(jobs.iter().flat_map(|(job, _)| job.contents()));
        let mut waiting = Vec::with_capacity(jobs.len());
        let me = jobs.first().map(|(job, _)| lander(job).to_string());
        let first = {
            let mut st = lock(&self.batcher.state);
            for (job, rx) in jobs {
                let who = json!({
                    "folder": job.folder,
                    "agent": job.author.agent,
                    "model": job.author.model,
                    "task": job.task,
                });
                waiting.push((rx, who));
                st.note(lander(&job));
                st.queue.push_back(job);
            }
            !std::mem::replace(&mut st.running, true)
        };
        self.batcher.wake.notify_all();
        if first {
            self.lead(true);
        }
        let verdicts: Vec<Result<Outcome>> = waiting
            .into_iter()
            .map(|(rx, who)| self.await_verdict(&rx, who))
            .collect();
        if let Some(me) = me {
            lock(&self.batcher.state).note(&me);
        }
        // A group enters whole or not at all.
        if verdicts.iter().any(|v| matches!(v, Ok(Outcome::Landed(_)))) {
            charge.keep();
        }
        verdicts
    }

    /// Waits for the verdict of one queued job, leading a batch when asked to.
    fn await_verdict(&self, rx: &Receiver<Msg>, who: Value) -> Result<Outcome> {
        loop {
            match rx.recv() {
                Ok(Msg::Done(verdict)) => {
                    if let Err(e) = &verdict {
                        let mut refused = who.clone();
                        refused["code"] = json!(e.code);
                        refused["reason"] = e.details.get("reason").cloned().unwrap_or(Value::Null);
                        refused["message"] = json!(crate::dossier::brief(
                            &crate::stored::to_spanish(&e.message)
                        ));
                        refused = crate::server::kept_error(refused, e);
                        self.emit("land_rejected", refused);
                        if e.code == ErrorCode::Conflict {
                            let paths: Vec<Value> = e.details["conflicts"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|c| c.get("path").cloned())
                                .take(20)
                                .collect();
                            let mut c = who.clone();
                            c["paths"] = Value::Array(paths);
                            self.emit("conflict", c);
                        }
                    }
                    return verdict;
                }
                Ok(Msg::Lead) => self.lead(false),
                Err(_) => {
                    return Err(JigError::internal(
                        msg!(es: "el lote se interrumpió antes de contestar; repite jig land", en: "the batch was interrupted before answering; run jig land again").get(),
                    )
                    .with_next("jig land"));
                }
            }
        }
    }

    /// Runs the next batch: waits for company first when `window` (nobody was running before) and
    /// there is a sign of it, then hands the lead to the oldest `land` still waiting.
    fn lead(&self, window: bool) {
        let _guard = LeadGuard(&self.batcher);
        let cfg = self.tip_config().unwrap_or_default();
        let max = cfg.batch_max_size();
        let batch_id = self.batcher.next_batch_id();
        // Waiting only pays when the batch runs something (a check, or a zone's command) on this
        // server: sharing that run is the saving. Without one, whoever arrives while a batch runs
        // joins the next.
        let waits = window
            && (cfg.commands.check.is_some()
                || cfg
                    .zone_list()
                    .is_ok_and(|zones| zones.iter().any(|z| z.command.is_some())))
            && self.runs_commands();
        let jobs: Vec<Job> = {
            let mut st = lock(&self.batcher.state);
            if waits {
                let opened = st.queue.front().map_or_else(Instant::now, |j| j.enqueued);
                let span = cfg.batch_window();
                let deadline = opened + span;
                let company = self.batcher.expects_company(&st, span);
                while company && st.queue.len() < max {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    st = self
                        .batcher
                        .wake
                        .wait_timeout(st, deadline - now)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
            // A group is a batch of its own, whole, whatever the size limit says. And the leader says
            // every verdict of its batch, so a batch stops at the first job in another language.
            let lang = st.queue.front().map(|j| j.lang);
            let group = st.queue.front().and_then(|j| j.group);
            let n = match group {
                Some(g) => st.queue.iter().take_while(|j| j.group == Some(g)).count(),
                None => st
                    .queue
                    .iter()
                    .take(max)
                    .take_while(|j| j.group.is_none() && Some(j.lang) == lang)
                    .count(),
            };
            st.queue.drain(..n).collect()
        };
        self.process_batch(&jobs, batch_id);
        let mut st = lock(&self.batcher.state);
        while let Some(next) = st.queue.front() {
            if next.reply.send(Msg::Lead).is_ok() {
                return;
            }
            // Its thread is gone; nobody will read an answer.
            st.queue.pop_front();
        }
        st.running = false;
    }

    /// Gives every job its verdict.
    fn process_batch(&self, jobs: &[Job], batch_id: u64) {
        let _gate = self.ext.gate.enter();
        let _lang = jig_types::lang::enter(jobs.first().map(|j| j.lang));
        self.batcher.view_start(batch_id, jobs);
        self.emit(
            "land_batch_started",
            json!({
                "batch_id": batch_id,
                "size": jobs.len(),
                "members": jobs.iter().map(|j| json!({
                    "folder": j.folder, "agent": j.author.agent, "task": j.task,
                })).collect::<Vec<_>>(),
            }),
        );
        let mut batch = Batch {
            jobs,
            answered: vec![false; jobs.len()],
            opened: Instant::now(),
            id: batch_id,
            outcomes: (0..jobs.len()).map(|_| None).collect(),
        };
        let limit = self.replan_limit.load(std::sync::atomic::Ordering::Relaxed);
        let mut failure = busy(
            msg!(es: "el tronco avanzó demasiado rápido para confirmar el cambio; vuelve a intentar jig land", en: "the trunk moved too fast to confirm the change; try jig land again").get(),
        ).with_next("jig land");
        for attempt in 0..limit {
            match self.batch_pass(&mut batch, attempt, attempt + 1 < limit) {
                Ok(Pass::Done) => {
                    self.batcher.view_finish(&batch.outcomes);
                    return;
                }
                Ok(Pass::TipMoved) => {}
                Err(e) => {
                    failure = e;
                    break;
                }
            }
        }
        for i in batch.undecided() {
            batch.answer(i, Err(failure.clone()));
        }
        self.batcher.view_finish(&batch.outcomes);
    }

    /// One try at a batch: join, gate, settle, confirm. A change that clashed with an earlier member of
    /// the same batch is not answered yet (contract F7 §1): if that member then leaves by the gate the
    /// clash was false, so the change joins again against the real trunk in the next pass. `may_defer`
    /// is false on the last allowed pass: then the clash is answered as it stands.
    fn batch_pass(&self, batch: &mut Batch<'_>, attempt: usize, may_defer: bool) -> Result<Pass> {
        let mut deferred = false;
        let pass = self.batch_pass_inner(batch, attempt, may_defer, &mut deferred)?;
        Ok(if deferred && matches!(pass, Pass::Done) {
            Pass::TipMoved
        } else {
            pass
        })
    }

    fn batch_pass_inner(
        &self,
        batch: &mut Batch<'_>,
        attempt: usize,
        may_defer: bool,
        deferred: &mut bool,
    ) -> Result<Pass> {
        let undecided = batch.undecided();
        if undecided.is_empty() {
            return Ok(Pass::Done);
        }
        let (tip, tip_manifest, mut cfg) = self.tip_state()?;
        // A member that drops a `regenerate` rule merges without it (see `draft_config`).
        for job in batch.jobs {
            cfg = draft_config(&self.store, &job.base, &job.photo, &tip_manifest, &cfg)?;
        }
        let kit = MergeKit::new(&self.store, &cfg)?.following(self);
        let zones = cfg.zone_list()?;
        let jobs = batch.jobs;
        // A conditional change is judged against the tip this pass joins onto (the commit only
        // happens if the tip is still that one). If an earlier member of the batch touches one of
        // its paths it waits for the next pass, to be judged once that member is in the trunk.
        let mut earlier: BTreeSet<&RelPath> = BTreeSet::new();
        let mut admitted = Vec::with_capacity(undecided.len());
        for i in undecided {
            let job = &jobs[i];
            // Asked here too so that one refusal does not take its batch down with it.
            if let Err(e) = job
                .writer
                .admit(&self.home, self.base_name(), self.trunk())
                .and_then(|()| job.writer.admit_paths(job.mine.iter()))
            {
                batch.answer(i, Err(e));
                continue;
            }
            if let Err(e) = crate::land::check_unchanged(&self.store, &job.expect, tip) {
                batch.answer(i, Err(e));
                continue;
            }
            if job.expect.iter().any(|(p, _)| earlier.contains(p)) {
                if may_defer {
                    *deferred = true;
                } else {
                    batch.answer(
                        i,
                        Err(
                            busy(msg!(es: "el lote cambió mientras tanto; vuelve a intentar jig land", en: "the batch changed in the meantime; try jig land again").get())
                                .with_next("jig land"),
                        ),
                    );
                }
                continue;
            }
            earlier.extend(job.mine.iter());
            admitted.push(i);
        }
        let undecided = admitted;
        if undecided.is_empty() {
            return Ok(Pass::Done);
        }
        let inputs: Vec<BatchInput<'_>> = undecided
            .iter()
            .map(|&i| BatchInput {
                base: &jobs[i].base,
                photo: &jobs[i].photo,
            })
            .collect();
        let store = &self.store;
        let plan = plan_batch(
            &tip_manifest,
            &inputs,
            &kit.merger(),
            &mut |_, acc, merged| validate_config_change(store, merged, acc),
        );
        // All or nothing: one step of a group that does not join keeps every one out.
        let atomic = jobs.first().is_some_and(|j| j.group.is_some());
        if atomic
            && let Some(at) = plan
                .rejected
                .iter()
                .position(|(_, r)| !matches!(r, Rejection::Empty))
        {
            let mut rejected = plan.rejected;
            let (pos, rejection) = rejected.swap_remove(at);
            let verdict = self.refusal(tip, jobs, &undecided, undecided[pos], rejection);
            let error = verdict.err().unwrap_or_else(|| {
                JigError::internal(msg!(es: "un paso del grupo no entró y no dijo por qué", en: "a step of the group did not land and did not say why").get())
            });
            for i in undecided {
                batch.answer(i, Err(error.clone()));
            }
            return Ok(Pass::Done);
        }
        // A change the tree already holds is told so only once what holds it is in the trunk.
        let mut contained = Vec::new();
        for (pos, rejection) in plan.rejected {
            if matches!(rejection, Rejection::Empty) {
                // A change of generated files alone adds nothing until they are made again: with
                // nobody to do that, it is refused, never told it is already in the trunk.
                let job = &jobs[undecided[pos]];
                if let Some(off) = self.exec_off() {
                    let (base, mine) = (&job.base, &job.photo);
                    let lost = merge_files(base, mine, &tip_manifest, &kit.merger()).regenerate;
                    if !lost.is_empty() {
                        let refusal = crate::rulemerge::no_regeneration(off, &lost);
                        batch.answer(undecided[pos], Err(refusal));
                        continue;
                    }
                }
                contained.push(undecided[pos]);
                continue;
            }
            if may_defer
                && matches!(&rejection, Rejection::Conflict { blocking, .. } if !blocking.is_empty())
            {
                *deferred = true;
                continue;
            }
            let verdict = self.refusal(tip, jobs, &undecided, undecided[pos], rejection);
            batch.answer(undecided[pos], verdict);
        }
        let mut members: Vec<Member> = Vec::with_capacity(plan.members.len());
        for planned in plan.members {
            let job = undecided[planned.index];
            // A followed edit writes a path the folder never named: the writer must be let there too.
            let followed = planned.moved.iter().map(|m| &m.to);
            if let Err(e) = jobs[job].writer.admit_paths(followed) {
                batch.answer(job, Err(e));
                continue;
            }
            members.push(Member { job, planned });
        }
        if members.is_empty() {
            for i in contained {
                batch.answer(i, Ok(Outcome::Empty));
            }
            return Ok(Pass::Done);
        }
        // When no command of the project runs here, no working copy is needed: what joined enters as
        // it is. A member that needs a file regenerated cannot.
        if let Some(off) = self.exec_off() {
            if members.iter().any(|m| !m.planned.regenerate.is_empty()) {
                let again = || {
                    busy(msg!(es: "el lote cambió mientras tanto; vuelve a intentar jig land", en: "the batch changed in the meantime; try jig land again").get())
                        .with_next("jig land")
                };
                for m in members {
                    let error = if m.planned.regenerate.is_empty() {
                        again()
                    } else {
                        crate::rulemerge::no_regeneration(off, &m.planned.regenerate)
                    };
                    batch.answer(m.job, Err(error));
                }
                for i in contained {
                    batch.answer(i, Err(again()));
                }
                return Ok(Pass::Done);
            }
            let declared = cfg.commands.check.is_some()
                || zones.iter().any(|z| {
                    z.command.is_some()
                        && members.iter().any(|m| zone_touched(z, &m.planned.changes))
                });
            let pass = self.confirm(
                batch,
                Confirm {
                    tip,
                    tip_manifest: &tip_manifest,
                    zones: &zones,
                    members,
                    regenerated: Default::default(),
                    runs: 0,
                    checks: 0,
                    attempt,
                    gate_evidence: crate::dossier::GateEvidence {
                        exec_off: declared.then_some(off),
                        ..Default::default()
                    },
                },
            )?;
            if matches!(pass, Pass::Done) {
                for i in contained {
                    batch.answer(i, Ok(Outcome::Empty));
                }
            }
            return Ok(pass);
        }
        let size = members.len();
        let mut gate = Gate {
            p: self,
            batch: &mut *batch,
            tip_manifest: &tip_manifest,
            cfg: &cfg,
            zones: &zones,
            kit: &kit,
            members,
            passed: BTreeMap::new(),
            failed: BTreeMap::new(),
            observed: BTreeMap::new(),
            runs: 0,
            checks: 0,
            size,
            fatal: None,
        };
        gate.p.batcher.view_phase("check");
        let settled = settle(&mut gate, cfg.bisect_max_checks());
        if let Some(e) = gate.fatal.take() {
            return Err(e);
        }
        let mut members = std::mem::take(&mut gate.members);
        let unverified = members.split_off(settled.commit);
        for m in unverified {
            gate.batch.answer(
                m.job,
                Err(busy(
                    msg!(es: "lote demasiado roto: se agotaron las corridas de check sin dar un veredicto; vuelve a intentar jig land", en: "batch too broken: the check runs ran out without a verdict; try jig land again").get(),
                ).with_next("jig land")),
            );
        }
        if atomic && members.len() < size {
            // The culprit already has its error; the rest of the group stays out with it.
            for m in members {
                gate.batch.answer(
                    m.job,
                    Err(busy(
                        msg!(es: "otro paso del mismo grupo no pasó la comprobación: no entra ninguno", en: "another step of the same group failed the check: none of them lands").get(),
                    )),
                );
            }
            return Ok(Pass::Done);
        }
        let regenerated = gate.passed.remove(&settled.commit).unwrap_or_default();
        let gate_evidence = gate.observed.remove(&settled.commit).unwrap_or_default();
        let (runs, checks) = (gate.runs, gate.checks);
        drop(gate);
        let whole = members.len() == size;
        // A change the tree already held may have been held only by a member that left: it is joined
        // again against the real trunk in the next pass, not sent back to its author. `Busy` is left
        // for the last pass allowed.
        let finish = |batch: &mut Batch<'_>, entered: bool, deferred: &mut bool| {
            for &i in &contained {
                if entered && whole {
                    batch.answer(i, Ok(Outcome::Empty));
                } else if may_defer {
                    *deferred = true;
                } else {
                    batch.answer(
                        i,
                        Err(
                            busy(msg!(es: "el lote cambió mientras tanto; vuelve a intentar jig land", en: "the batch changed in the meantime; try jig land again").get())
                                .with_next("jig land"),
                        ),
                    );
                }
            }
        };
        if members.is_empty() {
            finish(batch, false, deferred);
            return Ok(Pass::Done);
        }
        let pass = self.confirm(
            batch,
            Confirm {
                tip,
                tip_manifest: &tip_manifest,
                zones: &zones,
                members,
                regenerated,
                runs,
                checks,
                attempt,
                gate_evidence,
            },
        )?;
        if matches!(pass, Pass::Done) {
            finish(batch, true, deferred);
        }
        Ok(pass)
    }

    /// The error of a change that did not join the batch (or `Empty`).
    fn refusal(
        &self,
        tip: TxId,
        jobs: &[Job],
        undecided: &[usize],
        refused: usize,
        rejection: Rejection<JigError>,
    ) -> Result<Outcome> {
        match rejection {
            Rejection::Empty => Ok(Outcome::Empty),
            Rejection::Vetoed(e) => Err(e),
            Rejection::Conflict {
                conflicts,
                blocking,
            } => Err(self.batch_conflict(tip, jobs, undecided, refused, &conflicts, &blocking)),
        }
    }

    fn batch_conflict(
        &self,
        tip: TxId,
        jobs: &[Job],
        undecided: &[usize],
        refused: usize,
        conflicts: &[FileConflict],
        blocking: &BTreeMap<RelPath, usize>,
    ) -> JigError {
        let mut list = self.conflict_list(jobs[refused].base_tx, conflicts);
        if let Some(items) = list.as_array_mut() {
            for item in items {
                let blocker = item["path"]
                    .as_str()
                    .and_then(|p| RelPath::new(p).ok())
                    .and_then(|p| blocking.get(&p).copied());
                if let Some(pos) = blocker {
                    let other = &jobs[undecided[pos]];
                    item["theirs_change"] = json!({
                        "tx": null,
                        "in_batch": true,
                        "folder": other.folder,
                        "motive": crate::dossier::brief(&other.motive),
                        "agent": other.author.agent,
                        "task": other.task,
                        "note": self.brief_of(&other.dossier),
                    });
                }
            }
        }
        let with_batch = !blocking.is_empty();
        let what = if with_batch {
            msg!(es: "chocan con el tronco o con otro cambio del mismo lote", en: "clash with the trunk or with another change in the same batch").get()
        } else {
            msg!(es: "chocan con el tronco", en: "clash with the trunk").get()
        };
        let mut message = tr!(es: "{} archivo(s) {what}", en: "{} file(s) {what}", conflicts.len());
        let hint = self.union_hint(conflicts);
        if !hint.is_empty() {
            message.push('\n');
            message.push_str(&hint);
        }
        JigError::new(ErrorCode::Conflict, message).with_details(json!({
            "reason": "file_conflict",
            "tip": tip.0,
            "conflicts": list,
            "batch": with_batch,
        }))
    }
}

/// What confirming a batch needs.
struct Confirm<'a> {
    tip: TxId,
    tip_manifest: &'a Manifest,
    zones: &'a [Zone],
    members: Vec<Member>,
    regenerated: Regenerated,
    runs: usize,
    checks: usize,
    attempt: usize,
    gate_evidence: crate::dossier::GateEvidence,
}

impl Project {
    /// Writes the members as consecutive records, durably and one at a time, then tells each
    /// waiting thread what it must write into its folder.
    fn confirm(&self, batch: &mut Batch<'_>, c: Confirm<'_>) -> Result<Pass> {
        let size = c.members.len();
        let jobs = batch.jobs;
        // The tree each member leaves: the planned one, with the regenerated paths on the last.
        let mut trees: Vec<Arc<Manifest>> = (c.members.iter())
            .map(|m| Arc::clone(&m.planned.after))
            .collect();
        if let Some(last) = trees.last_mut() {
            if !c.regenerated.is_empty() {
                let last = Arc::make_mut(last);
                for (path, entry) in &c.regenerated {
                    match entry {
                        Some(e) => last.entries.insert(path.clone(), *e),
                        None => last.entries.remove(path),
                    };
                }
                last.prune_dirs();
            }
            last.validate()?;
            // The regeneration may have written a new name.
            last.check_new_names(c.tip_manifest)?;
        }
        let mut hashes = Vec::with_capacity(size);
        let mut changes: Vec<Vec<Change>> = Vec::with_capacity(size);
        let mut previous = c.tip_manifest;
        for (tree, member) in trees.iter().zip(&c.members) {
            changes.push(diff(previous, tree));
            let job = &jobs[member.job];
            // Who asked stored its photo: a tree that is that photo is not stored again. Any other
            // enters after the one before, so it is kept as its changes against it.
            let hash = match hashes.last() {
                _ if **tree == *job.photo && self.store.contains(&job.photo_hash) => job.photo_hash,
                Some(before) => self.store.put_manifest_over(before, previous, tree)?,
                // The tip's tree is at hand: stored against it, nothing is read back.
                None if c.tip.0 > 0 => {
                    let at_tip = self.store.record_head(c.tip)?.manifest;
                    self.store
                        .put_manifest_over(&at_tip, c.tip_manifest, tree)?
                }
                None => self.store.put_manifest(tree)?,
            };
            hashes.push(hash);
            previous = tree;
        }
        self.store.sync_blobs()?;
        let mut records = Vec::with_capacity(size);
        let mut responses = Vec::with_capacity(size);
        let overlaps = overlaps(jobs, &c.members, c.zones);
        // The regeneration ran once over the tree of the whole batch and its result went into the
        // last member's tree (contract B.4.3): only that one regenerated; the others asked for it
        // and hold the trunk's version of the generated paths until their next `sync` (review RA9).
        let last_tx = c.tip.0 + size as u64;
        let regenerated_paths: Vec<&str> = c.regenerated.iter().map(|(p, _)| p.as_str()).collect();
        for (i, member) in c.members.iter().enumerate() {
            let job = &jobs[member.job];
            let tx = TxId(c.tip.0 + 1 + i as u64);
            let mut dossier = crate::dossier::final_dossier(
                &job.dossier,
                &c.gate_evidence,
                job.approved_by.as_deref(),
                &(0..size as u64)
                    .map(|j| c.tip.0 + 1 + j)
                    .collect::<Vec<_>>(),
                batch.id,
                tx.0,
            );
            if job.judge_exact
                && let Some(graft) = &mut dossier.graft
            {
                let before = if i == 0 {
                    c.tip_manifest
                } else {
                    &trees[i - 1]
                };
                graft.exact = member.planned.joined.is_empty()
                    && crate::graft::exactly_the_change(&job.base, &job.photo, before, &trees[i]);
            }
            let graft = dossier.graft.clone();
            // The record says it through its kind; the card only carried it here.
            let kind = dossier
                .reverts
                .take()
                .map_or(TxKind::Land, |of| TxKind::Revert { of });
            records.push(TxRecord {
                by_verifier: false,
                id: tx,
                parent: TxId(tx.0 - 1),
                manifest: hashes[i],
                changes: changes[i].clone(),
                kind,
                motive: job.motive.clone(),
                task: job.task.clone(),
                author: recorded_author(&job.author),
                folder: (!job.folder.is_empty()).then(|| FolderId(job.folder.clone())),
                time_unix_ms: now_ms(),
                dossier,
            });
            let waited = batch.opened.saturating_duration_since(job.enqueued);
            let others: Vec<Value> = c
                .members
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .take(WITH_CAP)
                .map(|(j, other)| {
                    let o = &jobs[other.job];
                    json!({
                        "tx": c.tip.0 + 1 + j as u64,
                        "folder": o.folder,
                        "agent": o.author.agent,
                        "motive": crate::dossier::brief(&o.motive),
                    })
                })
                .collect();
            let overlapping: Vec<Value> = overlaps[i]
                .iter()
                .map(|ov| {
                    let o = &jobs[c.members[ov.with].job];
                    json!({
                        "tx": c.tip.0 + 1 + ov.with as u64,
                        "folder": o.folder,
                        "agent": o.author.agent,
                        "motive": crate::dossier::brief(&o.motive),
                        "paths": ov.paths.iter().take(OVERLAP_PATHS).map(RelPath::as_str).collect::<Vec<_>>(),
                        "paths_more": ov.paths.len().saturating_sub(OVERLAP_PATHS),
                        "zones": ov.zones,
                    })
                })
                .collect();
            let mut response = json!({
                "landed": true,
                "tx": tx.0,
                "parent": tx.0 - 1,
                "folder": job.folder,
                "manifest": hashes[i],
                "changes": change_summary(&changes[i], LIST_CAP),
                "entered": change_summary(&diff(&job.photo, &trees[i]), LIST_CAP),
                "joined": joined_list(&member.planned.joined),
                "renumbered": renumbered_list(&member.planned.renumbered),
                // Always said, empty too: without it a copy takes the server to be an older one.
                "moved": member.planned.moved.iter().map(|m| m.to.as_str()).collect::<Vec<_>>(),
                "regenerated": if i + 1 == size { regenerated_paths.clone() } else { Vec::new() },
                "regenerate_pending": if i + 1 == size {
                    Vec::new()
                } else {
                    member.planned.regenerate.iter().map(|r| r.path.as_str()).collect::<Vec<_>>()
                },
                "regenerated_in": if i + 1 == size || member.planned.regenerate.is_empty() {
                    Value::Null
                } else {
                    json!(last_tx)
                },
                // Only what really ran: the permission may change between the check and this answer.
                "checked": c.gate_evidence.check.is_some(),
                "check": c.gate_evidence.check.as_ref().map(|r| json!({"command": r.command, "duration_ms": r.duration_ms})),
                "rechecks": 0,
                "replans": c.attempt,
                "next_step": tr!(es: "{} Ficha: jig show @{}.", en: "{} Details: jig show @{}.", NEXT_STEP.get(), tx.0),
                "batch": {
                    "id": batch.id,
                    "size": size,
                    "position": i + 1,
                    "checks": c.checks,
                    "runs": c.runs,
                    "window_ms_waited": waited.as_millis() as u64,
                    "culprit_search": c.runs > 1,
                    "with": others,
                    "overlaps": overlapping,
                },
            });
            if let Some(why) = check_skipped(&c.gate_evidence) {
                response["check_skipped"] = json!(why);
            }
            if let Some(graft) = graft {
                response["graft"] = json!(graft);
            }
            responses.push(response);
        }
        // Durable, in parallel (the drive flush is shared): after a power cut the records may be
        // there with their ledger entry lost, and the retry would renumber a migration twice or
        // enter the change again (review RA10).
        let stored: Vec<Result<()>> = std::thread::scope(|scope| {
            let handles: Vec<_> = c
                .members
                .iter()
                .zip(&responses)
                .map(|(member, response)| {
                    let home = &self.home;
                    let job = &jobs[member.job];
                    scope.spawn(move || {
                        ledger::store(
                            home,
                            &job.request_id,
                            &LedgerEntry {
                                op: "land".into(),
                                response: response.clone(),
                                // `own`: the photo is what the folder held when it asked.
                                check: Some(json!({
                                    "photo": job.photo_hash,
                                    "own": job.approved_by.is_none() && !job.judge_exact,
                                })),
                            },
                            true,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(JigError::internal(msg!(es: "no se pudo guardar el libro", en: "the ledger could not be saved").get())))
                })
                .collect()
        });
        stored.into_iter().collect::<Result<Vec<()>>>()?;
        let mut appended = 0usize;
        let mut failure = None;
        #[cfg(test)]
        if let Some(hook) = tests::BEFORE_COMMIT.take() {
            hook(self);
        }
        {
            let _critical = lock(&self.commit);
            if self.is_retired() {
                for member in &c.members {
                    ledger::forget(&self.home, &jobs[member.job].request_id);
                }
                return Err(busy(msg!(es: "el proyecto se está borrando: no entra nada", en: "the project is being deleted: nothing lands").get()));
            }
            crate::util::crash_point("land_before_append");
            if self.store.tip() != c.tip {
                // The entries written for this attempt describe a `@N` that will not exist.
                for member in &c.members {
                    ledger::forget(&self.home, &jobs[member.job].request_id);
                }
                return Ok(Pass::TipMoved);
            }
            // The steps of one group go in with one write: a `jigd` killed midway keeps none.
            if jobs[c.members[0].job].group.is_some() {
                let _as = jobs[c.members[0].job].writer.clone().enter();
                for (record, tree) in records.iter().zip(&trees) {
                    self.store
                        .remember_manifest(&record.manifest, Arc::clone(tree));
                }
                match self.store.append_all(&records) {
                    Ok(()) => appended = records.len(),
                    Err(e) => failure = Some(e),
                }
            } else {
                // One flush for the batch: nobody is answered before it, and the tip does not move
                // until it is done. Each change is still admitted on its own.
                // Just stored: whoever reads the new tip need not rebuild it.
                for (record, tree) in records.iter().zip(&trees) {
                    self.store
                        .remember_manifest(&record.manifest, Arc::clone(tree));
                }
                (appended, failure) =
                    self.store
                        .append_prefix(&records, c.tip_manifest, &trees, |at| {
                            jobs[c.members[at].job].writer.clone().enter()
                        });
            }
            // A window that opened since the admission: what did not enter is not remembered as if it had.
            if failure.as_ref().is_some_and(|e| {
                matches!(e.code, ErrorCode::Forbidden | ErrorCode::Unauthenticated)
            }) {
                for member in c.members.iter().skip(appended) {
                    ledger::forget(&self.home, &jobs[member.job].request_id);
                }
            }
        }
        crate::util::crash_point("land_after_append");
        if appended > 0 {
            self.ext.event(json!({
                "event": "batch",
                "project": self.name,
                "size": appended,
                "first_tx": c.tip.0 + 1,
                "last_tx": c.tip.0 + appended as u64,
                "checks": c.checks,
                "runs": c.runs,
                "culprit_search": c.runs > 1,
                "ms": batch.opened.elapsed().as_millis() as u64,
            }));
            for (member, record) in c.members.iter().zip(&records).take(appended) {
                let job = &jobs[member.job];
                let mut entered = json!({
                    "tx": record.id.0,
                    "folder": job.folder,
                    "agent": job.author.agent,
                    "model": job.author.model,
                    "task": job.task,
                    "batch_id": batch.id,
                    "batch_size": appended,
                    "first_tx": c.tip.0 + 1,
                    "checked": c.gate_evidence.check.is_some(),
                });
                if let Some(why) = check_skipped(&c.gate_evidence) {
                    entered["check_skipped"] = json!(why);
                }
                self.emit("land_entered", entered);
            }
            self.verify_notify();
            self.search_notify();
        }
        let mut trees = trees.into_iter();
        for (i, (member, response)) in c.members.iter().zip(responses).enumerate() {
            let after = trees.next().expect("one tree per member");
            let verdict = if i < appended {
                Ok(Outcome::Landed(Landed {
                    tx: records[i].id.0,
                    after,
                    response,
                }))
            } else {
                Err(failure.clone().unwrap_or_else(|| {
                    JigError::internal(
                        msg!(es: "el registro no se escribió", en: "the record was not written")
                            .get(),
                    )
                }))
            };
            batch.answer(member.job, verdict);
        }
        Ok(Pass::Done)
    }

    /// Writes a history worked out on the tip before its first record, all of it at once. `Some`
    /// with the tip there is now, and nothing written, if something else entered.
    pub(crate) fn commit_chain(&self, records: &[TxRecord]) -> Result<Option<TxId>> {
        let writer = crate::writer::Writer::current();
        writer.admit(&self.home, self.base_name(), self.trunk())?;
        writer.admit_paths((records.iter()).flat_map(|r| r.changes.iter().map(|c| &c.path)))?;
        #[cfg(test)]
        if let Some(hook) = tests::BEFORE_COMMIT.take() {
            hook(self);
        }
        let _critical = lock(&self.commit);
        if self.is_retired() {
            return Err(busy(msg!(es: "el proyecto se está borrando: no entra nada", en: "the project is being deleted: nothing lands").get()));
        }
        let tip = self.store.tip();
        if records.first().is_some_and(|r| r.parent != tip) {
            return Ok(Some(tip));
        }
        self.store.append_history(records)?;
        Ok(None)
    }

    /// Tells that the records of [`Project::commit_chain`] entered.
    pub(crate) fn announce_chain(&self, records: &[TxRecord], batch_id: u64) {
        let Some(first) = records.first() else {
            return;
        };
        let (size, first) = (records.len(), first.id.0);
        self.ext.event(json!({
            "event": "batch",
            "project": self.name,
            "size": size,
            "first_tx": first,
            "last_tx": first + size as u64 - 1,
            "checks": 0,
            "runs": 0,
            "culprit_search": false,
        }));
        for record in records {
            self.emit(
                "land_entered",
                json!({
                    "tx": record.id.0,
                    "folder": "",
                    "agent": record.author.agent,
                    "model": record.author.model,
                    "task": record.task,
                    "batch_id": batch_id,
                    "batch_size": size,
                    "first_tx": first,
                    "checked": false,
                }),
            );
        }
        self.verify_notify();
        self.search_notify();
    }

    /// The path of the batch folder.
    pub(crate) fn batch_dir(&self) -> std::path::PathBuf {
        self.scratch_root().join(BATCH_DIR)
    }
}

/// Another member whose own change touched paths or zones a member touched too.
struct Overlap {
    /// Position of the other member in the batch.
    with: usize,
    paths: Vec<RelPath>,
    zones: Vec<String>,
}

/// For each member, the overlaps with the others.
fn overlaps(jobs: &[Job], members: &[Member], zones: &[Zone]) -> Vec<Vec<Overlap>> {
    let zone_names = |paths: &BTreeSet<RelPath>| -> BTreeSet<String> {
        zones
            .iter()
            .filter(|z| {
                paths
                    .iter()
                    .any(|p| z.globs.iter().any(|g| g.matches(p.as_str())))
            })
            .map(|z| z.name.clone())
            .collect()
    };
    let zoned: Vec<BTreeSet<String>> = members
        .iter()
        .map(|m| zone_names(&jobs[m.job].mine))
        .collect();
    (0..members.len())
        .map(|i| {
            let mine = &jobs[members[i].job].mine;
            (0..members.len())
                .filter(|j| *j != i)
                .filter_map(|j| {
                    let paths: Vec<RelPath> = mine
                        .intersection(&jobs[members[j].job].mine)
                        .cloned()
                        .collect();
                    let shared: Vec<String> = zoned[i].intersection(&zoned[j]).cloned().collect();
                    (!paths.is_empty() || !shared.is_empty()).then_some(Overlap {
                        with: j,
                        paths,
                        zones: shared,
                    })
                })
                .collect()
        })
        .collect()
}

/// The author as the record keeps it. A folder card or a held change saved before the daemon's name
/// was reserved may still carry it.
pub(crate) fn recorded_author(author: &Author) -> Author {
    let mut author = author.clone();
    if crate::caller::names_the_daemon(&author.agent) {
        author.agent = "agent".into();
    }
    author
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jig_types::{EntryKind, TxRecord};
    use std::cell::Cell;
    use std::sync::mpsc;

    /// Runs once, between the ledger entries and the commit of the next batch (the moment the
    /// trunk can move under a batch: no other way in is reachable from outside).
    type Hook = Box<dyn FnOnce(&Project)>;
    // Per thread: the batch is led by the thread that submits. A global hook would be taken by
    // whichever test of the binary lands next, on its own project.
    thread_local! {
        pub(crate) static BEFORE_COMMIT: Cell<Option<Hook>> = const { Cell::new(None) };
    }

    fn file(store: &jig_store::Store, text: &str) -> Entry {
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: store.put_bytes(text.as_bytes()).unwrap(),
            size: text.len() as u64,
        }
    }

    fn tree(store: &jig_store::Store, files: &[(&str, &str)]) -> Manifest {
        let mut m = Manifest::new();
        for (p, t) in files {
            m.entries.insert(RelPath::new(p).unwrap(), file(store, t));
        }
        m
    }

    pub(crate) fn record(
        store: &jig_store::Store,
        id: u64,
        from: &Manifest,
        to: &Manifest,
    ) -> TxRecord {
        TxRecord {
            by_verifier: false,
            id: TxId(id),
            parent: TxId(id - 1),
            manifest: store.put_manifest(to).unwrap(),
            changes: diff(from, to),
            kind: if id == 1 {
                TxKind::Import
            } else {
                TxKind::Land
            },
            motive: "otro".into(),
            task: String::new(),
            author: Author {
                agent: "otro".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 0,
            dossier: Default::default(),
        }
    }

    struct Setup {
        _home: tempfile::TempDir,
        _work: tempfile::TempDir,
        project: Project,
        tip: Manifest,
    }

    fn setup() -> Setup {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "p").unwrap();
        let tip = tree(&store, &[("a.txt", "a\n"), ("b.txt", "b\n")]);
        store
            .append(&record(&store, 1, &Manifest::new(), &tip))
            .unwrap();
        store.sync_blobs().unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        Setup {
            _home: home,
            _work: work,
            project,
            tip,
        }
    }

    fn job(s: &Setup, request_id: &str, files: &[(&str, &str)]) -> (Job, mpsc::Receiver<Msg>) {
        let store = &s.project.store;
        let mut photo = s.tip.clone();
        for (p, t) in files {
            photo
                .entries
                .insert(RelPath::new(p).unwrap(), file(store, t));
        }
        let photo_hash = store.put_manifest(&photo).unwrap();
        store.sync_blobs().unwrap();
        let (tx, rx) = mpsc::channel();
        let job = Job {
            request_id: request_id.into(),
            folder: "p-01".into(),
            photo_hash,
            base: Arc::new(s.tip.clone()),
            mine: files
                .iter()
                .map(|(p, _)| RelPath::new(p).unwrap())
                .collect(),
            photo: Arc::new(photo),
            base_tx: 1,
            expect: Vec::new(),
            motive: "mío".into(),
            task: "t".into(),
            author: Author {
                agent: "yo".into(),
                model: None,
                human: None,
                responsible: None,
            },
            approved_by: None,
            dossier: Dossier::default(),
            group: None,
            judge_exact: false,
            writer: crate::writer::Writer::current(),
            lang: jig_types::lang::current(),
            enqueued: Instant::now(),
            reply: tx,
        };
        (job, rx)
    }

    /// Makes the trunk advance by one record that adds `files`, just before the next commit.
    fn advance_trunk_once(tip: &Manifest, files: &[(&'static str, &'static str)]) {
        let tip = tip.clone();
        let files = files.to_vec();
        BEFORE_COMMIT.set(Some(Box::new(move |p: &Project| {
            let mut next = tip.clone();
            for (path, text) in &files {
                next.entries
                    .insert(RelPath::new(path).unwrap(), file(&p.store, text));
            }
            p.store.append(&record(&p.store, 2, &tip, &next)).unwrap();
        })));
    }

    #[test]
    fn a_trunk_that_moves_under_the_batch_makes_it_join_again_and_the_entry_names_the_new_number() {
        let s = setup();
        advance_trunk_once(&s.tip, &[("other.txt", "otro\n")]);
        let (job, rx) = job(&s, "r-moved", &[("new.txt", "nuevo\n")]);
        let outcome = s.project.submit(job, &rx).unwrap();
        let Outcome::Landed(landed) = outcome else {
            panic!("it must enter");
        };
        assert_eq!(landed.tx, 3, "after the trunk's own @2");
        assert!(
            landed
                .after
                .get(&RelPath::new("other.txt").unwrap())
                .is_some()
        );
        let entry = ledger::lookup(&s.project.home, "r-moved").unwrap().unwrap();
        assert_eq!(entry.response["tx"], 3);
        assert_eq!(s.project.store.tip(), TxId(3));
    }

    #[test]
    fn an_attempt_the_trunk_overtook_leaves_no_ledger_entry_when_the_change_then_clashes() {
        let s = setup();
        // The trunk gets `new.txt` with other content: the second attempt clashes.
        advance_trunk_once(&s.tip, &[("new.txt", "del tronco\n")]);
        let (job, rx) = job(&s, "r-clash", &[("new.txt", "mío\n")]);
        let err = s.project.submit(job, &rx).unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        assert!(
            ledger::lookup(&s.project.home, "r-clash")
                .unwrap()
                .is_none(),
            "the entry of the attempt that never landed must be gone"
        );
        assert_eq!(s.project.store.tip(), TxId(2));
    }
}
