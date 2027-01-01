//! The queue of verification jobs (P16 §2): the server submits, runners claim with a lease and keep it
//! alive with heartbeats, and a lease that goes silent puts the job back. In memory: after a restart the
//! round starts again. Time is always passed in, so the rules are tested on a simulated clock.

// lang:file

use jig_types::msg;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use jig_types::{ErrorCode, JigError, Manifest, Result};
use serde::{Deserialize, Serialize};

use crate::exec::{Scope, Task};

mod one_shot;
use one_shot::OneShot;
pub use one_shot::{
    JOB_RETAIN_MS, JobCaps, JobView, Known, MAX_ENDED_JOBS, MAX_ENDED_JOBS_TOTAL, Submitter,
};

/// How long a lease lives without a heartbeat.
pub const LEASE_MS: u64 = 60_000;
/// Leases a job may lose before it ends without a result.
pub const MAX_LOSSES: u32 = 3;
/// How long a runner counts as connected after it last spoke.
pub const PRESENCE_MS: u64 = 60_000;
/// What a job may take beyond the limit of its own commands before it is taken back from its runner.
pub const JOB_GRACE_MS: u64 = 300_000;
/// How long a runner that overran a job gets no other; it doubles each time it happens again.
pub const COOLDOWN_MS: u64 = 600_000;
/// The most doublings of [`COOLDOWN_MS`].
const COOLDOWN_DOUBLINGS: u32 = 8;

/// The label a runner announces when it runs the test groups of a job (`[[verify.group]]`).
pub const GROUPS_LABEL: &str = "jig-groups";

/// The labels a runner needs for `task` in a project that asks for `runs_on`.
pub fn required_labels(task: &Task, runs_on: &[String]) -> Vec<String> {
    let mut need = runs_on.to_vec();
    let groups = match task {
        Task::Select(b) | Task::Ask(b) => !b.groups.is_empty(),
        // A repeat of a run that had groups.
        Task::Command { line, .. } => line.contains(crate::affected::STEP),
        Task::Check { .. } | Task::Job(_) => false,
    };
    if groups {
        need.push(GROUPS_LABEL.to_string());
    }
    need
}

/// Separates the parts of a runner's identity: the name people use (its `sub`), then what tells apart two
/// tokens that share it (issuer and key). Leases belong to the whole identity; revocations to the name.
pub const ID_SEPARATOR: char = '\u{1f}';

/// The name people use for a runner.
pub fn public_id(runner: &str) -> &str {
    runner.split(ID_SEPARATOR).next().unwrap_or(runner)
}

/// Who a runner is and whose it is, as the results it produces say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RunnerCard {
    pub issuer: Option<String>,
    pub name: Option<String>,
    pub group: Option<String>,
    /// The identity that registered it.
    pub registered_by: Option<String>,
}

/// What a runner receives when it claims a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub job_id: String,
    pub project: String,
    /// The project's own id: one deleted and created again under the same name has another.
    #[serde(default)]
    pub project_id: String,
    /// How many times the project changed group.
    #[serde(default)]
    pub group_generation: u64,
    pub trunk: String,
    pub tx: u64,
    /// Hash of the tree under test.
    pub manifest: String,
    pub task: Task,
    /// The variables of the folder the commands expect (`JIG_*`, `GOFLAGS`).
    pub env: Vec<(String, String)>,
    /// Variables of the runner's environment the project asks for.
    pub env_passthrough: Vec<String>,
    /// `[commands] isolated_home`.
    pub isolated_home: bool,
}

/// How a runner says a job ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobResult {
    pub job_id: String,
    pub manifest: String,
    /// `false` when nothing was run (nothing with tests changed, or only materializing).
    pub ran: bool,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    /// The tail of the output.
    pub output: String,
    pub command: String,
    pub scope: Scope,
    pub fallback: Option<String>,
    pub env: String,
    /// The packages `affected` picked (`Ran::selected`).
    #[serde(default)]
    pub selected: Vec<String>,
}

/// A job to submit; the queue gives it its id.
#[derive(Debug, Clone)]
pub struct NewJob {
    /// `job_id` is ignored.
    pub spec: JobSpec,
    pub tree: Arc<Manifest>,
    /// Labels a runner must have.
    pub runs_on: Vec<String>,
    /// `fast` or `full`, for whoever looks at the queue.
    pub level: String,
    /// When it was queued, milliseconds since the Unix epoch.
    pub queued_ms: u64,
    /// Among the jobs that wait, the lowest goes first; the oldest of equal rank.
    pub rank: usize,
}

/// A job as `verify_status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobInfo {
    pub job_id: String,
    pub trunk: String,
    pub tx: u64,
    pub level: String,
    /// `queued` or `claimed`.
    pub state: &'static str,
    pub runner: Option<String>,
    pub queued_ms: u64,
    pub claimed_ms: Option<u64>,
    pub runs_on: Vec<String>,
}

/// The job a runner holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunnerJob {
    pub job_id: String,
    pub project: String,
    pub trunk: String,
    pub tx: u64,
    pub claimed_ms: u64,
}

/// Who ran a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunBy {
    pub id: String,
    /// What [`Queue::named`] knows this result's author by: its runner and what the token it claimed
    /// the job with said, whatever later tokens of the runner say.
    #[serde(skip)]
    pub reference: String,
    pub labels: Vec<String>,
    #[serde(flatten)]
    pub card: RunnerCard,
}

/// Where a submitted job stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Done(Box<JobResult>),
    /// Its lease was lost [`MAX_LOSSES`] times.
    Lost,
    /// A runner holds it.
    Running,
    /// Nobody holds it; `ready` says whether a connected runner could take it.
    Waiting {
        ready: bool,
    },
    /// The queue does not know it.
    Unknown,
}

/// A runner that spoke recently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunnerInfo {
    /// The group of its token, to decide who sees the runner; not part of the answer.
    #[serde(skip)]
    pub group: Option<String>,
    pub id: String,
    /// The `iss` of its token: two runners may share an `id` under two issuers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    pub labels: Vec<String>,
    pub projects: Vec<String>,
    pub last_seen_ms: u64,
    pub job: Option<RunnerJob>,
    /// Jobs it overran since it last finished one in time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overdue: Option<u32>,
    /// It gets no job before this.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_until_ms: Option<u64>,
}

#[derive(Debug)]
struct Lease {
    runner: String,
    token: String,
    until_ms: u64,
    claimed_ms: u64,
    /// What the token that claimed it says of its runner.
    who: Option<Who>,
}

#[derive(Debug)]
struct Entry {
    job: NewJob,
    lease: Option<Lease>,
    /// The `(runner, token)` of the last lease taken back from a runner that lost access.
    withdrawn: Option<(String, String)>,
    losses: u32,
    result: Option<Box<JobResult>>,
    /// Runners it checks: only an executor other than each of them may take it.
    excluded: Vec<Named>,
    /// Runners that held it past its deadline: they do not get it again.
    overdue: Vec<String>,
    /// Set for a job somebody asked for (`Task::Job`): leased once, never queued again.
    one: Option<OneShot>,
}

#[derive(Debug, Default)]
struct Presence {
    labels: Vec<String>,
    projects: Vec<String>,
    last_seen_ms: u64,
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    jobs: HashMap<String, Entry>,
    order: VecDeque<String>,
    runners: HashMap<String, Presence>,
    denied: HashSet<String>,
    cards: HashMap<String, RunnerCard>,
    /// What the last token of each holder says.
    who: HashMap<String, Who>,
    /// The authors of results: one entry for each runner and what its token said.
    ran: Vec<Named>,
    /// Zero means [`LEASE_MS`].
    lease_ms: u64,
    /// `None` means [`JOB_GRACE_MS`].
    grace_ms: Option<u64>,
    /// `None` means [`COOLDOWN_MS`].
    cooldown_ms: Option<u64>,
    /// Per runner that overran: how many times and until when it gets nothing.
    overran: HashMap<String, (u32, u64)>,
    /// Who finished each job, until its submitter asks.
    finished: HashMap<String, RunBy>,
}

impl State {
    fn lease_ms(&self) -> u64 {
        if self.lease_ms == 0 {
            LEASE_MS
        } else {
            self.lease_ms
        }
    }

    fn reap(&mut self, now_ms: u64) {
        let grace = self.grace_ms.unwrap_or(one_shot::GRACE_MS);
        for entry in self.jobs.values_mut() {
            let limit = entry.job.spec.task.limit_ms().saturating_add(grace);
            let one = entry.one.is_some();
            let expired = entry.lease.as_ref().is_some_and(|l| {
                l.until_ms <= now_ms || one && now_ms.saturating_sub(l.claimed_ms) >= limit
            });
            if expired {
                entry.drop_lease();
                entry.losses += 1;
            }
        }
        self.purge_one_shots(now_ms);
    }

    fn cooling(&self, runner: &str, now_ms: u64) -> bool {
        let overran = self.overran.get(&runner_of(runner));
        overran.is_some_and(|c| now_ms < c.1)
    }

    fn may_check(&self, runner: &str, excluded: &[Named]) -> bool {
        let who = self.who.get(runner);
        let runner = runner_of(runner);
        excluded.iter().all(|e| e.other_than(&runner, who))
    }

    /// The authors behind each [`RunBy::reference`]; one it does not know has nobody behind it.
    fn named(&self, references: &[String]) -> Vec<Named> {
        references
            .iter()
            .map(|id| {
                let known = self.ran.iter().find(|n| n.id == *id);
                known.cloned().unwrap_or_else(|| Named {
                    id: id.clone(),
                    who: None,
                })
            })
            .collect()
    }

    /// The [`RunBy::reference`] of `runner` ([`runner_key`]) as `who`.
    fn author(&mut self, runner: &str, who: Option<Who>) -> String {
        let same = |n: &&Named| n.id.split_once(ID_SEPARATOR).map(|p| p.1) == Some(runner);
        if let Some(known) = self.ran.iter().filter(same).find(|n| n.who == who) {
            return known.id.clone();
        }
        let id = format!("{}{ID_SEPARATOR}{runner}", self.ran.len());
        self.ran.push(Named {
            id: id.clone(),
            who,
        });
        id
    }

    fn ready(
        &self,
        project: &str,
        runs_on: &[String],
        excluded: &[Named],
        overdue: &[String],
        now_ms: u64,
    ) -> bool {
        self.runners.iter().any(|(id, p)| {
            !self.denies(id)
                && !overdue.iter().any(|r| r == runner_of(id).as_str())
                // Running a job somebody asked for, it takes no verification until it ends.
                && !self.on_a_job(id)
                && !self.cooling(id, now_ms)
                && self.may_check(id, excluded)
                && now_ms.saturating_sub(p.last_seen_ms) < PRESENCE_MS
                && p.projects.iter().any(|x| x == project)
                && labels_cover(&p.labels, runs_on)
        })
    }

    fn held(&mut self, runner: &str, job_id: &str, token: &str) -> Result<&mut Entry> {
        self.jobs
            .get_mut(job_id)
            .filter(|e| {
                e.lease
                    .as_ref()
                    .is_some_and(|l| l.runner == runner && l.token == token)
            })
            .ok_or_else(lease_lost)
    }

    fn denies(&self, runner: &str) -> bool {
        self.denied.iter().any(|key| is_named(runner, key))
    }

    fn revoked(&self, runner: &str) -> Result<()> {
        if !self.denies(runner) {
            return Ok(());
        }
        Err(JigError::new(
            ErrorCode::Forbidden,
            msg!(es: "este runner está revocado", en: "this runner is revoked").get(),
        )
        .with_details(serde_json::json!({"reason": "runner_revoked"})))
    }

    fn touch(&mut self, runner: &str, now_ms: u64) {
        if let Some(p) = self.runners.get_mut(runner) {
            p.last_seen_ms = now_ms;
        }
    }
}

/// The name revocations and records know a runner by: its issuer and `sub`.
pub fn runner_key(issuer: &str, id: &str) -> String {
    if issuer.is_empty() {
        return id.to_string();
    }
    format!("{issuer}{ID_SEPARATOR}{id}")
}

/// The `sub` in a [`runner_key`].
pub fn key_id(key: &str) -> &str {
    key.rsplit(ID_SEPARATOR).next().unwrap_or(key)
}

/// The [`runner_key`] of whoever holds as `holder` (`sub`, issuer, key): what cooldowns, overdue jobs
/// and confirmations belong to, so that another key of the same runner changes none of them.
fn runner_of(holder: &str) -> String {
    let mut parts = holder.split(ID_SEPARATOR);
    let id = parts.next().unwrap_or_default();
    runner_key(parts.next().unwrap_or_default(), id)
}

/// Whether `key` names the runner `holder` (`sub`, issuer, key). A bare `sub` names it whatever its issuer.
fn is_named(holder: &str, key: &str) -> bool {
    let mut parts = holder.split(ID_SEPARATOR);
    let id = parts.next().unwrap_or_default();
    key == id || key == runner_key(parts.next().unwrap_or_default(), id)
}

fn lease_lost() -> JigError {
    JigError::new(
        ErrorCode::Gone,
        msg!(
            es: "el arrendamiento de este trabajo ya no vale",
            en: "the lease on this job is no longer valid"
        )
        .get(),
    )
    .with_details(serde_json::json!({"reason": "lease_lost"}))
}

/// Whether a result of `task` may say that nothing was run: only when nothing had to be.
fn may_run_nothing(task: &Task, scope: Scope) -> bool {
    match task {
        Task::Command { .. } | Task::Job(_) => false,
        Task::Check { command, .. } => command.is_none(),
        Task::Ask(_) => true,
        Task::Select(b) => b.affected.is_some() && !b.full_due && scope == Scope::Unchanged,
    }
}

/// Whether a runner with `labels` satisfies `runs_on`.
pub fn labels_cover(labels: &[String], runs_on: &[String]) -> bool {
    runs_on.iter().all(|need| labels.iter().any(|l| l == need))
}

/// The automatic labels of this machine.
pub fn own_labels() -> Vec<String> {
    vec![
        std::env::consts::OS.to_string(),
        std::env::consts::ARCH.to_string(),
    ]
}

/// The organisation behind a runner: the `responsible` of its token within one issuer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Org {
    /// The verified `iss` of the token.
    pub issuer: String,
    pub responsible: String,
}

/// Who a runner is, as its token says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Who {
    /// Thumbprint of the key the token is bound to.
    pub jkt: String,
    /// The verified `iss` of the token: the `owners` are names only within it.
    #[serde(default)]
    pub issuer: String,
    /// The people or organisations behind it (`responsible`, `human`).
    pub owners: Vec<String>,
    /// The organisation left out of `owners` because a person stands for the runner: still shared
    /// with a runner of that organisation that names no person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_owner: Option<String>,
    /// The organisation whose machine it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<Org>,
    /// The server trusts the machines of one organisation to check each other.
    #[serde(default)]
    pub trust_org: bool,
}

impl Who {
    /// Whether the two are two executors: another key, and owners known on both sides and apart. An
    /// owner is its `iss` and its name, so one name under two issuers is two owners. A token that
    /// names nobody, or whose issuer is unknown, is nobody's second opinion. Two keys of one trusted organisation
    /// (`org`) also count.
    pub fn independent(&self, other: &Who) -> bool {
        let apart = !self.issuer.is_empty()
            && !other.issuer.is_empty()
            && !self.owners.is_empty()
            && !other.owners.is_empty()
            && (self.issuer != other.issuer
                || !(self.owners.iter().any(|o| other.owners.contains(o))
                    || self.org_owner.iter().any(|o| other.owners.contains(o))
                    || other.org_owner.iter().any(|o| self.owners.contains(o))));
        let trusted = self.trust_org
            && self.org.is_some()
            && self.org == other.org
            && !self.jkt.is_empty()
            && !other.jkt.is_empty();
        self.jkt != other.jkt && (apart || trusted)
    }
}

/// A runner named with what is known of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    pub id: String,
    pub who: Option<Who>,
}

impl Named {
    /// Whether `id`, known as `who`, is an executor other than this one.
    pub fn other_than(&self, id: &str, who: Option<&Who>) -> bool {
        // Executors are also told apart by `sub`: the same one of two issuers is not a second opinion.
        key_id(&self.id) != key_id(id)
            && self
                .who
                .as_ref()
                .zip(who)
                .is_some_and(|(a, b)| a.independent(b))
    }
}

/// The queue shared by the verifiers and the runner operations of one server.
#[derive(Debug, Default)]
pub struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until something changes, at most `limit`.
    pub fn wait(&self, limit: Duration) {
        let guard = self.lock();
        drop(
            self.changed
                .wait_timeout(guard, limit)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    pub fn submit(&self, job: NewJob) -> String {
        self.submit_excluding(job, Vec::new())
    }

    /// Sets how long a lease lives without a heartbeat.
    pub fn set_lease(&self, lease: Duration) {
        self.lock().lease_ms = lease.as_millis() as u64;
    }

    pub fn lease_ms(&self) -> u64 {
        self.lock().lease_ms()
    }

    /// Sets what a job may take beyond the limit of its commands.
    pub fn set_grace(&self, grace: Duration) {
        self.lock().grace_ms = Some(grace.as_millis() as u64);
    }

    /// Sets how long a runner that overran a job gets no other, the first time.
    pub fn set_cooldown(&self, cooldown: Duration) {
        self.lock().cooldown_ms = Some(cooldown.as_millis() as u64);
    }

    /// Takes `job_id` back from a runner that has held it longer than `run_ms` (the limit of its
    /// commands) plus the grace: the job waits for another runner and the old lease no longer counts,
    /// however alive its heartbeats. That runner gets no job for a while, twice as long each time.
    /// Returns it and that while, in milliseconds.
    pub fn take_back_overdue(
        &self,
        job_id: &str,
        run_ms: u64,
        now_ms: u64,
    ) -> Option<(String, u64)> {
        let mut s = self.lock();
        s.reap(now_ms);
        let limit = run_ms.saturating_add(s.grace_ms.unwrap_or(JOB_GRACE_MS));
        let entry = s.jobs.get_mut(job_id)?;
        let lease = entry
            .lease
            .take_if(|l| now_ms.saturating_sub(l.claimed_ms) >= limit)?;
        entry.losses += 1;
        let runner = runner_of(&lease.runner);
        entry.overdue.push(runner.clone());
        let base = s.cooldown_ms.unwrap_or(COOLDOWN_MS);
        let (times, until) = s.overran.entry(runner.clone()).or_default();
        let wait = base.saturating_mul(1 << (*times).min(COOLDOWN_DOUBLINGS));
        *times = times.saturating_add(1);
        *until = now_ms.saturating_add(wait);
        drop(s);
        self.changed.notify_all();
        Some((runner, wait))
    }

    /// Whether a connected runner of `project` would be a second executor for one of `of` but for
    /// their being of one organisation.
    pub fn kept_apart_by_organisation(&self, project: &str, of: &[String], now_ms: u64) -> bool {
        let s = self.lock();
        let apart = |one: &str, two: &str| {
            let author = s.ran.iter().find(|n| n.id == one);
            let (Some(a), Some(b)) = (author.and_then(|n| n.who.as_ref()), s.who.get(two)) else {
                return false;
            };
            key_id(one) != key_id(two)
                && a.jkt != b.jkt
                && a.org.is_some()
                && a.org == b.org
                && !a.independent(b)
        };
        s.runners.iter().any(|(holder, p)| {
            !s.denies(holder)
                && now_ms.saturating_sub(p.last_seen_ms) < PRESENCE_MS
                && p.projects.iter().any(|x| x == project)
                && of.iter().any(|one| apart(one, holder))
        })
    }

    /// What the token of `runner` says of it.
    pub fn identify(&self, runner: &str, who: Who) {
        self.lock().who.insert(runner.to_string(), who);
    }

    /// The authors of results by their [`RunBy::reference`].
    pub fn named(&self, ids: &[String]) -> Vec<Named> {
        self.lock().named(ids)
    }

    /// Like [`Queue::submit`], for a job only an executor other than each of `excluded` may take.
    pub fn submit_excluding(&self, mut job: NewJob, excluded: Vec<String>) -> String {
        let mut s = self.lock();
        s.next += 1;
        let excluded = s.named(&excluded);
        // Unguessable: nobody learns from a number how many jobs there are, or which may exist.
        // The counter only stands in when the system gives no randomness.
        let id = crate::client::random_id()
            .map_or_else(|_| format!("J{}", s.next), |random| format!("J{random}"));
        job.spec.job_id = id.clone();
        s.jobs.insert(
            id.clone(),
            Entry {
                job,
                lease: None,
                withdrawn: None,
                losses: 0,
                result: None,
                excluded,
                overdue: Vec::new(),
                one: None,
            },
        );
        s.order.push_back(id.clone());
        drop(s);
        self.changed.notify_all();
        id
    }

    /// What to say of the results of `runner`.
    pub fn introduce(&self, runner: &str, card: RunnerCard) {
        self.lock().cards.insert(runner.to_string(), card);
    }

    /// Records that `runner` is connected and gives it the oldest job it can take, with its lease.
    pub fn claim(
        &self,
        runner: &str,
        labels: &[String],
        projects: &[String],
        now_ms: u64,
    ) -> Result<Option<(JobSpec, String)>> {
        let mut s = self.lock();
        s.revoked(runner)?;
        s.runners.insert(
            runner.to_string(),
            Presence {
                labels: labels.to_vec(),
                projects: projects.to_vec(),
                last_seen_ms: now_ms,
            },
        );
        s.reap(now_ms);
        if s.cooling(runner, now_ms) {
            return Ok(None);
        }
        let lease_ms = s.lease_ms();
        let takes = |id: &&String| {
            let checks = |e: &Entry| s.may_check(runner, &e.excluded);
            s.jobs.get(*id).is_some_and(|e| {
                e.lease.is_none()
                    && e.result.is_none()
                    && !e.ended()
                    && e.losses < MAX_LOSSES
                    && projects.contains(&e.job.spec.project)
                    && labels_cover(labels, &e.job.runs_on)
                    && checks(e)
                    && !e.overdue.iter().any(|r| *r == runner_of(runner))
            })
        };
        // Verification goes before the jobs somebody asked for; within each, by rank and then the oldest.
        let found = s.order.iter().filter(takes).min_by_key(|id| {
            let entry = s.jobs.get(*id);
            entry.map(|e| (e.one.is_some(), e.job.rank))
        });
        let Some(id) = found.cloned() else {
            return Ok(None);
        };
        // Unguessable: the lease is part of what lets a request touch the job.
        let token = crate::client::random_id()?;
        let who = s.who.get(runner).cloned();
        let Some(entry) = s.jobs.get_mut(&id) else {
            return Ok(None);
        };
        if let Some(one) = &mut entry.one {
            one.claimed(public_id(runner), now_ms);
        }
        entry.lease = Some(Lease {
            runner: runner.to_string(),
            token: token.clone(),
            until_ms: now_ms + lease_ms,
            claimed_ms: now_ms,
            who,
        });
        let spec = entry.job.spec.clone();
        drop(s);
        self.changed.notify_all();
        Ok(Some((spec, token)))
    }

    /// Renews a lease; `true` asks the runner to stop (the job was cancelled).
    pub fn heartbeat(&self, runner: &str, job_id: &str, token: &str, now_ms: u64) -> Result<bool> {
        let mut s = self.lock();
        s.revoked(runner)?;
        s.reap(now_ms);
        // A job that is not there says nothing: it does not keep its runner "connected".
        if !s.jobs.contains_key(job_id) {
            return Ok(true);
        }
        if s.jobs.get(job_id).is_some_and(Entry::canceled) {
            return Ok(true);
        }
        let lease_ms = s.lease_ms();
        let entry = s.held(runner, job_id, token)?;
        if let Some(lease) = &mut entry.lease {
            lease.until_ms = now_ms + lease_ms;
        }
        s.touch(runner, now_ms);
        Ok(false)
    }

    /// The project of `job_id`, to decide who may hear of it.
    pub fn project_of(&self, job_id: &str) -> Option<String> {
        let s = self.lock();
        s.jobs.get(job_id).map(|e| e.job.spec.project.clone())
    }

    /// Whether `runner` had the lease `token` of `job_id` until it was taken back.
    pub fn withdrawn_from(&self, runner: &str, job_id: &str, token: &str) -> bool {
        self.lock().jobs.get(job_id).is_some_and(|e| {
            e.withdrawn
                .as_ref()
                .is_some_and(|(r, t)| r == runner && t == token)
        })
    }

    /// The job a runner holds: what it may download.
    pub fn leased(
        &self,
        runner: &str,
        job_id: &str,
        token: &str,
        now_ms: u64,
    ) -> Result<(JobSpec, Arc<Manifest>)> {
        let mut s = self.lock();
        s.revoked(runner)?;
        s.reap(now_ms);
        let entry = s.held(runner, job_id, token)?;
        let leased = (entry.job.spec.clone(), Arc::clone(&entry.job.tree));
        s.touch(runner, now_ms);
        Ok(leased)
    }

    /// Accepts the result of the runner that holds the current lease, for the tree of the job.
    pub fn complete(
        &self,
        runner: &str,
        token: &str,
        result: JobResult,
        now_ms: u64,
    ) -> Result<()> {
        let mut s = self.lock();
        s.revoked(runner)?;
        s.touch(runner, now_ms);
        s.reap(now_ms);
        let entry = s.held(runner, &result.job_id, token)?;
        if !result.ran && !may_run_nothing(&entry.job.spec.task, result.scope) {
            return Err(JigError::new(
                ErrorCode::Forbidden,
                msg!(
                    es: "este trabajo pide correr la batería: un resultado sin ejecución no vale",
                    en: "this job asks to run the test suite: a result without a run is not valid"
                )
                .get(),
            )
            .with_details(serde_json::json!({"reason": "nothing_run"})));
        }
        if entry.job.spec.manifest != result.manifest {
            return Err(JigError::new(
                ErrorCode::Forbidden,
                msg!(
                    es: "el resultado es de un árbol distinto del trabajo",
                    en: "the result is for a different tree than the job's"
                )
                .get(),
            )
            .with_details(serde_json::json!({"reason": "tree_mismatch"})));
        }
        let job_id = result.job_id.clone();
        // Nobody waits for it in the server and it confirms nothing: no author is recorded.
        if let Some(one) = &mut entry.one {
            one.done(&result, now_ms);
            entry.lease = None;
            drop(s);
            self.changed.notify_all();
            return Ok(());
        }
        let who = entry.lease.take().and_then(|l| l.who);
        entry.result = Some(Box::new(result));
        if !s.cooling(runner, now_ms) {
            s.overran.remove(&runner_of(runner));
        }
        let labels = s
            .runners
            .get(runner)
            .map(|p| p.labels.clone())
            .unwrap_or_default();
        let card = s.cards.get(runner).cloned().unwrap_or_default();
        let reference = s.author(&runner_of(runner), who);
        s.finished.insert(
            job_id,
            RunBy {
                id: public_id(runner).to_string(),
                reference,
                labels,
                card,
            },
        );
        drop(s);
        self.changed.notify_all();
        Ok(())
    }

    /// Where `job_id` stands. A finished job (done or lost) leaves the queue with this answer.
    pub fn step(&self, job_id: &str, now_ms: u64) -> Step {
        let mut s = self.lock();
        s.reap(now_ms);
        let Some(entry) = s.jobs.get(job_id) else {
            return Step::Unknown;
        };
        if let Some(result) = &entry.result {
            let step = Step::Done(result.clone());
            forget(&mut s, job_id);
            step
        } else if entry.lease.is_some() {
            Step::Running
        } else if entry.losses >= MAX_LOSSES {
            forget(&mut s, job_id);
            Step::Lost
        } else {
            let ready = s.ready(
                &entry.job.spec.project,
                &entry.job.runs_on,
                &entry.excluded,
                &entry.overdue,
                now_ms,
            );
            Step::Waiting { ready }
        }
    }

    /// Takes a job out (cancelled, or taken back by the embedded runner). Its runner is told to stop at
    /// its next heartbeat.
    pub fn remove(&self, job_id: &str) {
        forget(&mut self.lock(), job_id);
    }

    /// Takes back every lease on a job of `project` (it changed hands): whoever held one is refused from
    /// now on and the job waits again, without counting as a loss. Returns how many.
    pub fn withdraw(&self, project: &str) -> usize {
        let mut s = self.lock();
        let mut back = 0;
        for entry in s.jobs.values_mut() {
            let was = entry
                .lease
                .as_ref()
                .map(|l| (l.runner.clone(), l.token.clone()));
            if entry.job.spec.project == project && entry.drop_lease() {
                entry.withdrawn = was;
                back += 1;
            }
        }
        drop(s);
        self.changed.notify_all();
        back
    }

    /// Takes back one lease: its holder may no longer have the job, which waits for another runner.
    pub fn release(&self, job_id: &str, token: &str) {
        let mut s = self.lock();
        if let Some(entry) = s.jobs.get_mut(job_id)
            && entry.lease.as_ref().is_some_and(|l| l.token == token)
        {
            entry.drop_lease();
        }
        drop(s);
        self.changed.notify_all();
    }

    /// Takes back the leases of the runner `key` on the projects `lost` says it may no longer work for.
    pub fn release_runner(&self, key: &str, lost: impl Fn(&str) -> bool) {
        let mut s = self.lock();
        for entry in s.jobs.values_mut() {
            let held = entry.lease.as_ref();
            if held.is_some_and(|l| is_named(&l.runner, key)) && lost(&entry.job.spec.project) {
                entry.withdrawn = entry
                    .lease
                    .as_ref()
                    .map(|l| (l.runner.clone(), l.token.clone()));
                entry.drop_lease();
            }
        }
        drop(s);
        self.changed.notify_all();
    }

    /// Whether a connected runner could take work of `project`.
    pub fn ready(&self, project: &str, runs_on: &[String], now_ms: u64) -> bool {
        self.lock().ready(project, runs_on, &[], &[], now_ms)
    }

    /// Like [`Queue::ready`], not counting the runners `excluded`.
    pub fn ready_excluding(
        &self,
        project: &str,
        runs_on: &[String],
        excluded: &[String],
        now_ms: u64,
    ) -> bool {
        let s = self.lock();
        let excluded = s.named(excluded);
        s.ready(project, runs_on, &excluded, &[], now_ms)
    }

    /// The jobs of one trunk of `project` that have no result yet, oldest first.
    pub fn jobs(&self, project: &str, trunk: &str, now_ms: u64) -> Vec<JobInfo> {
        let mut s = self.lock();
        s.reap(now_ms);
        s.order
            .iter()
            .filter_map(|id| s.jobs.get(id).map(|e| (id, e)))
            // Only verification: `verify_status` and whoever cancels a round see no other jobs.
            .filter(|(_, e)| e.one.is_none())
            .filter(|(_, e)| {
                e.result.is_none() && e.job.spec.project == project && e.job.spec.trunk == trunk
            })
            .map(|(id, e)| JobInfo {
                job_id: id.clone(),
                trunk: e.job.spec.trunk.clone(),
                tx: e.job.spec.tx,
                level: e.job.level.clone(),
                state: if e.lease.is_some() {
                    "claimed"
                } else {
                    "queued"
                },
                runner: e.lease.as_ref().map(|l| public_id(&l.runner).to_string()),
                queued_ms: e.job.queued_ms,
                claimed_ms: e.lease.as_ref().map(|l| l.claimed_ms),
                runs_on: e.job.runs_on.clone(),
            })
            .collect()
    }

    /// Who finished `job_id`; asked once.
    pub fn take_run_by(&self, job_id: &str) -> Option<RunBy> {
        self.lock().finished.remove(job_id)
    }

    /// The runners connected now and how many jobs wait; with `project`, only its runners and jobs.
    pub fn list(
        &self,
        project: Option<&str>,
        visible: impl Fn(&str) -> bool,
        now_ms: u64,
    ) -> (Vec<RunnerInfo>, usize) {
        let wanted = |p: &str| project.is_none_or(|w| w == p) && visible(p);
        let mut s = self.lock();
        s.reap(now_ms);
        let mut list: Vec<RunnerInfo> = s
            .runners
            .iter()
            .filter(|(_, p)| now_ms.saturating_sub(p.last_seen_ms) < PRESENCE_MS)
            .filter(|(_, p)| project.is_none() || p.projects.iter().any(|x| wanted(x)))
            .map(|(id, p)| RunnerInfo {
                overdue: s.overran.get(&runner_of(id)).map(|c| c.0),
                cooldown_until_ms: s
                    .overran
                    .get(&runner_of(id))
                    .map(|c| c.1)
                    .filter(|u| *u > now_ms),
                id: public_id(id).to_string(),
                issuer: id
                    .split(ID_SEPARATOR)
                    .nth(1)
                    .filter(|i| !i.is_empty())
                    .map(str::to_string),
                group: s.cards.get(id).and_then(|c| c.group.clone()),
                labels: p.labels.clone(),
                projects: p.projects.clone(),
                last_seen_ms: p.last_seen_ms,
                job: s
                    .jobs
                    .iter()
                    .filter(|(_, e)| wanted(&e.job.spec.project))
                    .find_map(|(job, e)| {
                        let lease = e.lease.as_ref().filter(|l| l.runner == *id)?;
                        Some(RunnerJob {
                            job_id: job.clone(),
                            project: e.job.spec.project.clone(),
                            trunk: e.job.spec.trunk.clone(),
                            tx: e.job.spec.tx,
                            claimed_ms: lease.claimed_ms,
                        })
                    }),
            })
            .collect();
        list.sort_by(|a, b| (&a.id, &a.issuer).cmp(&(&b.id, &b.issuer)));
        let queued = s
            .jobs
            .values()
            .filter(|e| {
                e.lease.is_none() && e.result.is_none() && !e.ended() && wanted(&e.job.spec.project)
            })
            .count();
        (list, queued)
    }

    /// The keys [`Queue::revoke`] was given, also those that could not be saved.
    pub fn denied(&self) -> Vec<String> {
        self.lock().denied.iter().cloned().collect()
    }

    /// Stops listening to a runner and puts back what it held; returns how many jobs went back.
    pub fn revoke(&self, key: &str) -> usize {
        let mut s = self.lock();
        s.denied.insert(key.to_string());
        s.runners.retain(|id, _| !is_named(id, key));
        let mut back = 0;
        for entry in s.jobs.values_mut() {
            if entry
                .lease
                .as_ref()
                .is_some_and(|l| is_named(&l.runner, key))
            {
                entry.drop_lease();
                // A job somebody asked for does not go back: it is lost.
                back += usize::from(entry.one.is_none());
            }
        }
        drop(s);
        self.changed.notify_all();
        back
    }
}

fn forget(s: &mut State, job_id: &str) {
    s.jobs.remove(job_id);
    s.order.retain(|id| id != job_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(project: &str, runs_on: &[&str]) -> NewJob {
        NewJob {
            spec: JobSpec {
                job_id: String::new(),
                project: project.into(),
                project_id: "p".into(),
                group_generation: 0,
                trunk: "principal".into(),
                tx: 1,
                manifest: "m".into(),
                task: Task::Command {
                    line: "true".into(),
                    timeout_ms: 1000,
                },
                env: Vec::new(),
                env_passthrough: Vec::new(),
                isolated_home: false,
            },
            tree: Arc::new(Manifest::new()),
            runs_on: runs_on.iter().map(|s| s.to_string()).collect(),
            level: "fast".into(),
            queued_ms: 0,
            rank: 0,
        }
    }

    #[test]
    fn the_lowest_rank_goes_first_and_the_oldest_of_equals() {
        let q = Queue::default();
        let ids: Vec<String> = [2, 1, 2, 0]
            .into_iter()
            .map(|rank| {
                q.submit(NewJob {
                    rank,
                    ..job("demo", &[])
                })
            })
            .collect();
        let claimed: Vec<String> = (0..ids.len())
            .map(|_| {
                let one = q.claim("mini", &[], &list(&["demo"]), 0).unwrap();
                one.expect("a job").0.job_id
            })
            .collect();
        assert_eq!(claimed, [3, 1, 0, 2].map(|i: usize| ids[i].clone()));
    }

    #[test]
    fn a_job_with_test_groups_only_goes_to_a_runner_that_announces_them() {
        // An affected-only run: the runner would pick a selection and could drop the groups unnoticed.
        let task = Task::Select(crate::exec::Battery {
            command: "t".into(),
            groups: vec!["web".into()],
            affected: Some("a".into()),
            ..Default::default()
        });
        let need = required_labels(&task, &[]);
        assert_eq!(need, [GROUPS_LABEL]);
        let queue = Queue::default();
        let mut new = job("p", &[]);
        new.spec.task = task;
        new.runs_on = need.clone();
        let projects = list(&["p"]);
        let claim = |who: &str, labels: &[String]| queue.claim(who, labels, &projects, 1).unwrap();
        claim("old", &[]);
        queue.submit(new);
        assert!(!queue.ready("p", &need, 1));
        assert!(
            claim("old", &[]).is_none(),
            "an old runner gets no group job"
        );
        assert!(claim("new", &list(&[GROUPS_LABEL])).is_some());
    }

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn result(job_id: &str) -> JobResult {
        JobResult {
            job_id: job_id.into(),
            manifest: "m".into(),
            ran: true,
            exit_code: 0,
            timed_out: false,
            duration_ms: 1,
            output: String::new(),
            command: "true".into(),
            scope: Scope::Given,
            fallback: None,
            env: String::new(),
            selected: Vec::new(),
        }
    }

    #[test]
    fn a_job_held_past_its_deadline_goes_to_another_runner() {
        let q = Queue::default();
        q.set_grace(Duration::from_millis(100));
        assert!(q.claim("mini", &[], &list(&["demo"]), 0).unwrap().is_none());
        let id = q.submit(job("demo", &[]));
        let (_, old) = q.claim("mini", &[], &list(&["demo"]), 0).unwrap().unwrap();
        assert!(!q.heartbeat("mini", &id, &old, 1000).unwrap());
        assert_eq!(q.take_back_overdue(&id, 1000, 1099), None);
        let taken = q.take_back_overdue(&id, 1000, 1100);
        assert_eq!(taken, Some(("mini".into(), COOLDOWN_MS)));
        assert_eq!(q.step(&id, 1100), Step::Waiting { ready: false });
        assert!(
            q.claim("mini", &[], &list(&["demo"]), 1100)
                .unwrap()
                .is_none()
        );
        assert!(
            q.claim("two", &[], &list(&["demo"]), 1100)
                .unwrap()
                .is_some()
        );
        let late = q.complete("mini", &old, result(&id), 1101).unwrap_err();
        assert_eq!(late.details["reason"], "lease_lost");
    }

    #[test]
    fn one_sub_of_two_issuers_is_two_runners() {
        let q = Queue::default();
        q.set_grace(Duration::ZERO);
        q.set_cooldown(Duration::from_millis(1000));
        let holder = |iss: &str, key: &str| ["mini", iss, key].join(&ID_SEPARATOR.to_string());
        let (a, b) = (
            holder("https://a.example", "k"),
            holder("https://b.example", "k"),
        );
        let claim = |who: &str, now| q.claim(who, &[], &list(&["demo"]), now).unwrap();
        let first = q.submit(job("demo", &[]));
        let second = q.submit(job("demo", &[]));
        let (_, lease_a) = claim(&a, 0).unwrap();
        assert!(
            q.heartbeat(&b, &first, &lease_a, 1).is_err(),
            "not b's lease"
        );
        assert_eq!(claim(&b, 1).unwrap().0.job_id, second);
        let taken = q.take_back_overdue(&first, 10, 10).map(|t| t.0);
        assert_eq!(taken, Some(runner_key("https://a.example", "mini")));
        q.remove(&second);
        // `a` cools down, whatever key it comes with; `b` takes what `a` overran.
        assert!(claim(&a, 20).is_none());
        assert!(claim(&holder("https://a.example", "other"), 20).is_none());
        assert_eq!(claim(&b, 20).unwrap().0.job_id, first);
        let listed = q.list(None, |_| true, 20).0;
        let of = |iss: &str| listed.iter().find(|r| r.issuer.as_deref() == Some(iss));
        assert_eq!(of("https://a.example").unwrap().overdue, Some(1));
        assert_eq!(of("https://b.example").unwrap().overdue, None);
        assert_eq!(q.revoke(&runner_key("https://a.example", "mini")), 0);
        assert!(q.claim(&a, &[], &list(&["demo"]), 30).is_err());
        assert!(q.claim(&b, &[], &list(&["demo"]), 30).is_ok());
    }

    #[test]
    fn a_runner_that_overruns_waits_longer_each_time() {
        let q = Queue::default();
        q.set_grace(Duration::ZERO);
        q.set_cooldown(Duration::from_millis(1000));
        let claim = |now| q.claim("mini", &[], &list(&["demo"]), now).unwrap();
        assert!(claim(0).is_none());
        let first = q.submit(job("demo", &[]));
        assert!(claim(0).is_some());
        assert_eq!(q.take_back_overdue(&first, 10, 10).map(|t| t.1), Some(1000));
        q.remove(&first);
        let second = q.submit(job("demo", &[]));
        assert!(claim(1009).is_none(), "cooling");
        assert!(!q.ready("demo", &[], 1009));
        assert_eq!(
            q.list(None, |_| true, 1009).0[0].cooldown_until_ms,
            Some(1010)
        );
        assert!(claim(1010).is_some());
        assert_eq!(
            q.take_back_overdue(&second, 10, 1020).map(|t| t.1),
            Some(2000)
        );
        assert_eq!(q.list(None, |_| true, 1020).0[0].overdue, Some(2));
    }

    #[test]
    fn an_owner_is_its_issuer_and_its_name() {
        let who = |jkt: &str, issuer: &str, owner: &str| Who {
            jkt: jkt.into(),
            issuer: issuer.into(),
            owners: list(&[owner]),
            org: None,
            org_owner: None,
            trust_org: true,
        };
        let ana = who("a", "https://one", "ana");
        assert!(ana.independent(&who("b", "https://two", "ana")));
        assert!(!ana.independent(&who("b", "https://one", "ana")));
        assert!(ana.independent(&who("b", "https://one", "bo")));
        assert!(!ana.independent(&who("a", "https://two", "ana")), "one key");
        // Without an issuer nobody can be told apart.
        assert!(!ana.independent(&who("b", "", "bo")));
        assert!(!who("a", "", "ana").independent(&who("b", "", "bo")));
    }

    #[test]
    fn a_result_keeps_who_claimed_its_job() {
        let q = Queue::default();
        let holder = ["mini", "https://a.example", "k"].join(&ID_SEPARATOR.to_string());
        let who = |owner: &str| Who {
            jkt: "k".into(),
            issuer: "https://a.example".into(),
            owners: list(&[owner]),
            org_owner: None,
            org: None,
            trust_org: false,
        };
        q.identify(&holder, who("ana"));
        let id = q.submit(job("demo", &[]));
        let claimed = q.claim(&holder, &[], &list(&["demo"]), 0).unwrap();
        let (_, lease) = claimed.unwrap();
        // Another token of the same key, before the answer.
        q.identify(&holder, who("bo"));
        q.complete(&holder, &lease, result(&id), 1).unwrap();
        let by = q.take_run_by(&id).unwrap();
        assert_eq!(by.id, "mini");
        assert_eq!(key_id(&by.reference), "mini");
        assert_eq!(q.named(&[by.reference])[0].who, Some(who("ana")));
    }

    #[test]
    fn a_person_stands_for_the_organisations_runner() {
        let who = |jkt: &str, issuer: &str, owner: &str, org_owner: Option<&str>| Who {
            jkt: jkt.into(),
            issuer: issuer.into(),
            owners: list(&[owner]),
            org_owner: org_owner.map(str::to_string),
            org: None,
            trust_org: false,
        };
        let ana = who("a", "i", "ana", Some("x"));
        assert!(ana.independent(&who("b", "i", "bo", Some("x"))));
        assert!(!ana.independent(&who("b", "i", "ana", Some("x"))));
        assert!(!ana.independent(&who("a", "i", "bo", Some("x"))), "one key");
        // A runner of the organisation that names nobody may be anybody's.
        assert!(!ana.independent(&who("b", "i", "x", None)));
        assert!(!who("b", "i", "x", None).independent(&ana));
        assert!(ana.independent(&who("b", "j", "ana", Some("x"))));
    }

    #[test]
    fn two_keys_of_one_trusted_organisation_are_two_executors() {
        let org = |issuer: &str| {
            Some(Org {
                issuer: issuer.into(),
                responsible: "org:1".into(),
            })
        };
        let who = |jkt: &str, org: Option<Org>| Who {
            jkt: jkt.into(),
            issuer: "i".into(),
            owners: list(&["org:1"]),
            org,
            org_owner: None,
            trust_org: true,
        };
        assert!(!who("a", None).independent(&who("b", None)));
        assert!(who("a", org("i")).independent(&who("b", org("i"))));
        assert!(!who("a", org("i")).independent(&who("a", org("i"))));
        assert!(!who("a", org("i")).independent(&who("b", org("j"))));
        assert!(!who("a", org("i")).independent(&who("b", None)));
        let first = Named {
            id: "r".into(),
            who: Some(who("a", org("i"))),
        };
        assert!(!first.other_than("r", Some(&who("b", org("i")))));
    }

    #[test]
    fn a_heartbeat_of_a_job_that_is_not_there_is_no_presence() {
        let q = Queue::default();
        assert!(q.claim("mini", &[], &list(&["demo"]), 0).unwrap().is_none());
        let later = PRESENCE_MS + 1;
        assert!(q.heartbeat("mini", "J99", "x", later).unwrap());
        assert!(!q.ready("demo", &[], later));
    }

    #[test]
    fn a_silent_runner_gives_the_job_back_and_its_old_lease_is_gone() {
        let q = Queue::default();
        let id = q.submit(job("demo", &[]));
        assert_eq!(q.step(&id, 0), Step::Waiting { ready: false });
        let (_, old) = q.claim("mini", &[], &list(&["demo"]), 0).unwrap().unwrap();
        assert_eq!(q.step(&id, 1), Step::Running);
        assert!(!q.heartbeat("mini", &id, &old, 30_000).unwrap());
        assert_eq!(q.step(&id, 30_000 + LEASE_MS - 1), Step::Running);
        // Switched off half way: the job waits again and nobody is there.
        let later = 30_000 + LEASE_MS;
        assert_eq!(q.step(&id, later), Step::Waiting { ready: false });
        let e = q.complete("mini", &old, result(&id), later).unwrap_err();
        assert_eq!(e.code, ErrorCode::Gone);
        let (spec, new) = q
            .claim("other", &[], &list(&["demo"]), later)
            .unwrap()
            .unwrap();
        assert_eq!(spec.job_id, id);
        q.complete("other", &new, result(&id), later + 1).unwrap();
        assert!(matches!(q.step(&id, later + 2), Step::Done(_)));
        assert_eq!(q.step(&id, later + 3), Step::Unknown);
    }

    #[test]
    fn three_lost_leases_end_without_a_result() {
        let q = Queue::default();
        let id = q.submit(job("demo", &[]));
        let mut now = 0;
        for _ in 0..MAX_LOSSES {
            assert!(
                q.claim("mini", &[], &list(&["demo"]), now)
                    .unwrap()
                    .is_some()
            );
            now += LEASE_MS;
        }
        assert_eq!(q.step(&id, now), Step::Lost);
    }

    #[test]
    fn a_job_goes_only_to_its_project_and_labels_and_never_to_a_revoked_runner() {
        let q = Queue::default();
        let id = q.submit(job("demo", &["macos"]));
        let other = q.claim("a", &list(&["macos"]), &list(&["x"]), 0).unwrap();
        assert!(other.is_none());
        let linux = q
            .claim("b", &list(&["linux"]), &list(&["demo"]), 0)
            .unwrap();
        assert!(linux.is_none());
        assert!(!q.ready("demo", &list(&["macos"]), 0));
        let (_, lease) = q
            .claim("c", &list(&["macos", "aarch64"]), &list(&["demo"]), 0)
            .unwrap()
            .unwrap();
        assert!(q.ready("demo", &list(&["macos"]), 0));
        assert_eq!(q.revoke("c"), 1);
        let e = q.heartbeat("c", &id, &lease, 1).unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
        assert_eq!(q.step(&id, 1), Step::Waiting { ready: false });
    }

    #[test]
    fn the_queue_says_who_holds_what_and_who_finished_it() {
        let q = Queue::default();
        let id = q.submit(job("demo", &["macos"]));
        let shown = q.jobs("demo", "principal", 1);
        assert_eq!((shown[0].state, shown[0].claimed_ms), ("queued", None));
        let (_, lease) = q
            .claim("mini", &list(&["macos"]), &list(&["demo"]), 5)
            .unwrap()
            .unwrap();
        let shown = q.jobs("demo", "principal", 6);
        assert_eq!(shown[0].runner.as_deref(), Some("mini"));
        assert_eq!(shown[0].claimed_ms, Some(5));
        assert!(q.jobs("demo", "v1", 6).is_empty());
        let (runners, queued) = q.list(Some("demo"), |_| true, 6);
        assert_eq!(runners[0].job.as_ref().map(|j| j.tx), Some(1));
        assert_eq!(queued, 0);
        assert!(q.list(Some("other"), |_| true, 6).0.is_empty());
        q.complete("mini", &lease, result(&id), 7).unwrap();
        assert_eq!(q.take_run_by(&id).map(|b| b.id), Some("mini".into()));
        assert_eq!(q.take_run_by(&id), None);
    }

    #[test]
    fn a_result_for_another_tree_is_refused() {
        let q = Queue::default();
        let id = q.submit(job("demo", &[]));
        let (_, lease) = q.claim("a", &[], &list(&["demo"]), 0).unwrap().unwrap();
        let mut wrong = result(&id);
        wrong.manifest = "other".into();
        let e = q.complete("a", &lease, wrong, 1).unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
    }
}
