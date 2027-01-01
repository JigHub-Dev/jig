//! The jobs somebody asked for (`job_submit`), in the same queue as the verification's: the same claim,
//! heartbeat, tree and result. What differs: they are leased once (a lost lease may be a deployment
//! half done, so they never run again), nobody in the server waits for them, and how they ended is kept
//! for a while to be asked for.

// lang:file

use jig_types::{msg, tr};
use std::sync::Arc;

use jig_types::{ErrorCode, JigError, Result};
use serde::Serialize;

use super::{Entry, JobResult, NewJob, Queue, State};
use crate::client::random_id;
use crate::exec::Task;

/// How long an ended job can still be asked for.
pub const JOB_RETAIN_MS: u64 = 3_600_000;
/// The most ended jobs of one project, and of the whole server, still remembered: each keeps its output.
pub const MAX_ENDED_JOBS: usize = 500;
pub const MAX_ENDED_JOBS_TOTAL: usize = 5000;

/// What may wait for a runner (`[net.limits] jobs_waiting_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobCaps {
    /// Of one identity in one project: a service asks with one identity for every project.
    pub per_identity: usize,
    pub per_project: usize,
    pub total: usize,
    /// Of what the waiting jobs of the whole server carry: `env`, outbox address and token.
    pub bytes_total: usize,
}

impl Default for JobCaps {
    fn default() -> JobCaps {
        JobCaps {
            per_identity: 200,
            per_project: 500,
            total: 5000,
            bytes_total: 64 * 1024 * 1024,
        }
    }
}
/// The most bytes of output kept with an ended job.
const OUTPUT_KEPT: usize = 40 * 1024;
/// What a job may take beyond the limit of its command: materializing and sending its files.
pub(super) const GRACE_MS: u64 = 1_800_000;

/// Who asks for a job and under which key.
#[derive(Debug, Clone)]
pub struct Submitter {
    /// Who the transport says is asking.
    pub who: String,
    /// Makes a repeated request one job, among those of `who` in the project.
    pub key: String,
    /// What was asked, field by field, to say what a repetition asks differently.
    pub print: Vec<(&'static str, String)>,
}

/// The job a key already names.
#[derive(Debug)]
pub struct Known {
    pub job_id: String,
    pub job: JobView,
    /// The fields of the request that are not those of the job.
    pub differs: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Done,
    Lost,
    Canceled,
}

#[derive(Debug)]
struct Outcome {
    exit_code: i32,
    timed_out: bool,
    duration_ms: u64,
    output: String,
}

/// What the queue knows of a job somebody asked for, besides what it knows of any job.
#[derive(Debug)]
pub(super) struct OneShot {
    by: Submitter,
    end: Option<End>,
    /// When it was first seen ended.
    ended_ms: Option<u64>,
    runner: Option<String>,
    claimed_ms: Option<u64>,
    outcome: Option<Outcome>,
}

impl OneShot {
    pub(super) fn claimed(&mut self, runner: &str, now_ms: u64) {
        self.runner = Some(runner.to_string());
        self.claimed_ms = Some(now_ms);
    }

    pub(super) fn done(&mut self, result: &JobResult, now_ms: u64) {
        let mut from = result.output.len().saturating_sub(OUTPUT_KEPT);
        while !result.output.is_char_boundary(from) {
            from += 1;
        }
        self.end = Some(End::Done);
        self.ended_ms = Some(now_ms);
        self.outcome = Some(Outcome {
            exit_code: result.exit_code,
            timed_out: result.timed_out,
            duration_ms: result.duration_ms,
            output: result.output[from..].to_string(),
        });
    }
}

impl Entry {
    pub(super) fn ended(&self) -> bool {
        self.one.as_ref().is_some_and(|o| o.end.is_some())
    }

    pub(super) fn canceled(&self) -> bool {
        self.one
            .as_ref()
            .is_some_and(|o| o.end == Some(End::Canceled))
    }

    /// Takes the lease away, if there is one. A verification job waits again; one somebody asked for
    /// is lost.
    pub(super) fn drop_lease(&mut self) -> bool {
        let had = self.lease.take().is_some();
        if had && let Some(one) = &mut self.one {
            one.end.get_or_insert(End::Lost);
        }
        had
    }
}

impl State {
    /// Whether `runner` holds a job somebody asked for.
    pub(super) fn on_a_job(&self, runner: &str) -> bool {
        self.jobs
            .values()
            .any(|e| e.one.is_some() && e.lease.as_ref().is_some_and(|l| l.runner == runner))
    }

    /// Dates what ended since the last look and forgets what ended long ago.
    pub(super) fn purge_one_shots(&mut self, now_ms: u64) {
        let mut gone = Vec::new();
        for (id, entry) in &mut self.jobs {
            let Some(one) = &mut entry.one else {
                continue;
            };
            if one.end.is_some() {
                // What only a runner of it needed.
                entry.job.tree = Arc::default();
                if let Task::Job(task) = &mut entry.job.spec.task {
                    task.env.clear();
                    task.outbox = None;
                }
                let at = *one.ended_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(at) >= JOB_RETAIN_MS {
                    gone.push(id.clone());
                }
            }
        }
        for id in gone {
            super::forget(self, &id);
        }
    }
}

/// A job somebody asked for, as `job_status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JobView {
    /// `queued`, `claimed`, `done`, `lost` or `canceled`.
    pub state: &'static str,
    pub runner: Option<String>,
    pub claimed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

fn view(entry: &Entry) -> Option<JobView> {
    let one = entry.one.as_ref()?;
    let state = match one.end {
        Some(End::Done) => "done",
        Some(End::Lost) => "lost",
        Some(End::Canceled) => "canceled",
        None if entry.lease.is_some() => "claimed",
        None => "queued",
    };
    let outcome = one.outcome.as_ref();
    Some(JobView {
        state,
        runner: one.runner.clone(),
        claimed_ms: one.claimed_ms,
        exit_code: outcome.map(|o| o.exit_code),
        timed_out: outcome.map(|o| o.timed_out),
        duration_ms: outcome.map(|o| o.duration_ms),
        output: outcome.map(|o| o.output.clone()),
    })
}

/// Whether the entry is the job of `project` as it is now.
fn of(entry: &Entry, project: &str, project_id: &str) -> bool {
    entry.one.is_some()
        && entry.job.spec.project == project
        && entry.job.spec.project_id == project_id
}

/// The job `by.who` asked for under `by.key` on this project.
fn keyed(s: &State, project: &str, project_id: &str, by: &Submitter) -> Option<Known> {
    s.jobs.iter().find_map(|(id, entry)| {
        let asked = &entry.one.as_ref()?.by;
        if !of(entry, project, project_id) || asked.who != by.who || asked.key != by.key {
            return None;
        }
        let differs = asked.print.iter().zip(&by.print);
        Some(Known {
            job_id: id.clone(),
            job: view(entry)?,
            differs: differs.filter(|(a, b)| a != b).map(|(a, _)| a.0).collect(),
        })
    })
}

/// What a waiting job carries of its request.
fn held(task: &Task) -> usize {
    let Task::Job(task) = task else {
        return 0;
    };
    let env: usize = task.env.iter().map(|(n, v)| n.len() + v.len()).sum();
    let outbox = task.outbox.as_ref();
    env + outbox.map_or(0, |o| o.url.len() + o.token.len())
}

/// The refusal of a cap, named in `details.reason`. No message says what the whole server holds.
fn full(reason: &str, message: String) -> JigError {
    JigError::new(ErrorCode::QuotaExceeded, message)
        .with_details(serde_json::json!({"reason": reason}))
}

impl Queue {
    /// The job a key already names; a key is remembered as long as its job.
    pub fn job_of_key(
        &self,
        project: &str,
        project_id: &str,
        by: &Submitter,
        now_ms: u64,
    ) -> Option<Known> {
        let mut s = self.lock();
        s.reap(now_ms);
        keyed(&s, project, project_id, by)
    }

    /// Queues a job somebody asked for and returns its id, and whether the key already named one:
    /// then nothing is queued or changed. `job.spec` says the project's id and group
    /// generation.
    pub fn submit_once(
        &self,
        mut job: NewJob,
        by: Submitter,
        caps: JobCaps,
        now_ms: u64,
    ) -> Result<(String, bool)> {
        // Unguessable and new after a restart: an old id never names another job.
        let id = format!("T-{}", random_id()?);
        let mut s = self.lock();
        s.reap(now_ms);
        let (project, project_id) = (job.spec.project.clone(), job.spec.project_id.clone());
        if let Some(known) = keyed(&s, &project, &project_id, &by) {
            return Ok((known.job_id, true));
        }
        let waiting = |e: &&Entry| e.one.is_some() && e.lease.is_none() && !e.ended();
        let here = |e: &&Entry| e.job.spec.project == project;
        let mine = |e: &&Entry| e.one.as_ref().is_some_and(|o| o.by.who == by.who);
        let of_mine = s.jobs.values().filter(waiting).filter(here).filter(mine);
        if of_mine.count() >= caps.per_identity {
            return Err(full(
                "jobs_waiting_per_identity",
                tr!(
                        es: "tu identidad ya tiene {} tareas esperando en {project} (jobs_waiting_per_identity)",
                        en: "your identity already has {} tasks waiting in {project} (jobs_waiting_per_identity)",
                    caps.per_identity
                ),
            ));
        }
        if s.jobs.values().filter(waiting).filter(here).count() >= caps.per_project {
            return Err(full(
                "jobs_waiting_per_project",
                tr!(
                        es: "{project} ya tiene {} tareas esperando (jobs_waiting_per_project)",
                        en: "{project} already has {} tasks waiting (jobs_waiting_per_project)",
                    caps.per_project
                ),
            ));
        }
        if s.jobs.values().filter(waiting).count() >= caps.total {
            return Err(full(
                "jobs_waiting_total",
                msg!(
                    es: "este servidor no admite más tareas esperando (jobs_waiting_total): prueba más tarde",
                    en: "this server accepts no more waiting tasks (jobs_waiting_total): try later"
                ).get()
                    .into(),
            ));
        }
        let bytes: usize = s
            .jobs
            .values()
            .filter(waiting)
            .map(|e| held(&e.job.spec.task))
            .sum();
        if bytes + held(&job.spec.task) > caps.bytes_total {
            return Err(full(
                "jobs_waiting_bytes_total",
                msg!(
                    es: "este servidor no admite más datos de tareas en espera (jobs_waiting_bytes_total): prueba más tarde",
                    en: "this server accepts no more data of waiting tasks (jobs_waiting_bytes_total): try later"
                ).get()
                    .into(),
            ));
        }
        let ended = |e: &&Entry| e.ended();
        if s.jobs.values().filter(ended).filter(here).count() >= MAX_ENDED_JOBS {
            return Err(full(
                "jobs_ended_per_project",
                tr!(
                    es: "{project} lleva demasiadas tareas en la última hora: espera",
                    en: "{project} has had too many tasks in the last hour: wait"),
            ));
        }
        if s.jobs.values().filter(ended).count() >= MAX_ENDED_JOBS_TOTAL {
            return Err(full(
                "jobs_ended_total",
                msg!(
                    es: "este servidor no admite más tareas por ahora: prueba más tarde",
                    en: "this server accepts no more tasks for now: try later"
                )
                .get()
                .into(),
            ));
        }
        // Jobs of one tree share it: thousands may wait.
        if let Some(known) = s.jobs.values().find(|e| {
            of(e, &project, &project_id) && !e.ended() && e.job.spec.manifest == job.spec.manifest
        }) {
            job.tree = Arc::clone(&known.job.tree);
        }
        job.spec.job_id = id.clone();
        s.jobs.insert(
            id.clone(),
            Entry {
                job,
                lease: None,
                withdrawn: None,
                losses: 0,
                result: None,
                excluded: Vec::new(),
                overdue: Vec::new(),
                one: Some(OneShot {
                    by,
                    end: None,
                    ended_ms: None,
                    runner: None,
                    claimed_ms: None,
                    outcome: None,
                }),
            },
        );
        s.order.push_back(id.clone());
        drop(s);
        self.changed.notify_all();
        Ok((id, false))
    }

    /// The job `job_id` somebody asked for on this project; `None` when the queue does not know it.
    pub fn job_view(
        &self,
        project: &str,
        project_id: &str,
        job_id: &str,
        now_ms: u64,
    ) -> Option<JobView> {
        let mut s = self.lock();
        s.reap(now_ms);
        s.jobs
            .get(job_id)
            .filter(|e| of(e, project, project_id))
            .and_then(view)
    }

    /// Cancels it. An ended job stays as it ended; the holder of a running one is told at its next
    /// heartbeat.
    pub fn cancel_once(
        &self,
        project: &str,
        project_id: &str,
        job_id: &str,
        now_ms: u64,
    ) -> Option<JobView> {
        let mut s = self.lock();
        s.reap(now_ms);
        let entry = s
            .jobs
            .get_mut(job_id)
            .filter(|e| of(e, project, project_id))?;
        if !entry.ended()
            && let Some(one) = &mut entry.one
        {
            one.end = Some(End::Canceled);
            one.ended_ms = Some(now_ms);
            entry.lease = None;
        }
        let seen = view(entry);
        drop(s);
        self.changed.notify_all();
        seen
    }

    /// Cancels the job just claimed because its project is no longer the one it was asked for.
    pub fn cancel_stale(&self, job_id: &str, now_ms: u64) {
        let found = {
            let s = self.lock();
            s.jobs
                .get(job_id)
                .map(|e| (e.job.spec.project.clone(), e.job.spec.project_id.clone()))
        };
        if let Some((project, project_id)) = found {
            self.cancel_once(&project, &project_id, job_id, now_ms);
        }
    }
}

#[cfg(test)]
mod tests {

    use super::super::{JobSpec, LEASE_MS};
    use super::*;
    use crate::exec::Scope;
    use crate::job::JobTask;

    fn job(task: Task) -> NewJob {
        NewJob {
            spec: JobSpec {
                job_id: String::new(),
                project: "p".into(),
                project_id: "id".into(),
                group_generation: 0,
                trunk: "principal".into(),
                tx: 1,
                manifest: "m".into(),
                task,
                env: Vec::new(),
                env_passthrough: Vec::new(),
                isolated_home: false,
            },
            tree: Arc::default(),
            runs_on: Vec::new(),
            level: "task".into(),
            queued_ms: 0,
            rank: 0,
        }
    }

    fn one() -> NewJob {
        job(Task::Job(Box::new(JobTask {
            name: "deploy".into(),
            line: "true".into(),
            timeout_ms: 1000,
            files: Vec::new(),
            env: Vec::new(),
            outbox: None,
            fresh: false,
            secrets: false,
        })))
    }

    fn by(key: &str) -> Submitter {
        Submitter {
            who: "ana".into(),
            key: key.into(),
            print: vec![("task", "deploy".into())],
        }
    }

    fn submit(queue: &Queue, job: NewJob, by: Submitter, now: u64) -> Result<String> {
        let asked = queue.submit_once(job, by, JobCaps::default(), now);
        asked.map(|(id, _)| id)
    }

    fn take(queue: &Queue, runner: &str, now: u64) -> Option<(JobSpec, String)> {
        queue.claim(runner, &[], &["p".into()], now).unwrap()
    }

    fn state(queue: &Queue, id: &str, now: u64) -> &'static str {
        queue.job_view("p", "id", id, now).unwrap().state
    }

    fn result(id: &str) -> JobResult {
        JobResult {
            job_id: id.into(),
            manifest: "m".into(),
            ran: true,
            exit_code: 3,
            timed_out: false,
            duration_ms: 5,
            output: "said".into(),
            command: "true".into(),
            scope: Scope::Given,
            fallback: None,
            env: String::new(),
            selected: Vec::new(),
        }
    }

    #[test]
    fn a_job_is_submitted_claimed_run_and_asked_for() {
        let queue = Queue::default();
        let id = submit(&queue, one(), by("k"), 0).unwrap();
        assert_eq!(submit(&queue, one(), by("k"), 1).unwrap(), id);
        assert_eq!(state(&queue, &id, 1), "queued");
        assert!(queue.jobs("p", "principal", 1).is_empty());
        let (spec, lease) = take(&queue, "r", 2).unwrap();
        assert_eq!(spec.job_id, id);
        assert_eq!(state(&queue, &id, 3), "claimed");
        queue.complete("r", &lease, result(&id), 4).unwrap();
        let done = queue.job_view("p", "id", &id, 5).unwrap();
        assert_eq!((done.state, done.exit_code), ("done", Some(3)));
        assert_eq!(done.output.as_deref(), Some("said"));
        assert!(queue.job_view("p", "other", &id, 5).is_none());
        assert!(queue.job_view("p", "id", &id, 4 + JOB_RETAIN_MS).is_none());
    }

    #[test]
    fn a_job_is_leased_once_and_a_lost_lease_never_queues_it_again() {
        let queue = Queue::default();
        let id = submit(&queue, one(), by("k"), 0).unwrap();
        take(&queue, "r", 0).unwrap();
        assert_eq!(state(&queue, &id, LEASE_MS + 1), "lost");
        assert!(take(&queue, "other", LEASE_MS + 2).is_none());
        let id = submit(&queue, one(), by("j"), 0).unwrap();
        take(&queue, "r", 0).unwrap();
        assert_eq!(queue.revoke("r"), 0);
        assert_eq!(state(&queue, &id, 1), "lost");
    }

    #[test]
    fn heartbeats_do_not_keep_a_job_past_its_deadline() {
        let queue = Queue::default();
        queue.set_grace(std::time::Duration::from_millis(0));
        let id = submit(&queue, one(), by("k"), 0).unwrap();
        let (_, lease) = take(&queue, "r", 0).unwrap();
        assert!(!queue.heartbeat("r", &id, &lease, 500).unwrap());
        assert!(queue.heartbeat("r", &id, &lease, 1000).is_err());
        assert_eq!(state(&queue, &id, 1001), "lost");
    }

    #[test]
    fn a_canceled_job_tells_its_runner_and_takes_no_result() {
        let queue = Queue::default();
        let id = submit(&queue, one(), by("k"), 0).unwrap();
        let (_, lease) = take(&queue, "r", 0).unwrap();
        for _ in 0..2 {
            let seen = queue.cancel_once("p", "id", &id, 1).unwrap();
            assert_eq!(seen.state, "canceled");
        }
        assert!(queue.heartbeat("r", &id, &lease, 2).unwrap());
        assert!(queue.complete("r", &lease, result(&id), 3).is_err());
        let waiting = submit(&queue, one(), by("j"), 4).unwrap();
        queue.cancel_once("p", "id", &waiting, 5).unwrap();
        assert!(take(&queue, "r", 6).is_none());
    }

    #[test]
    fn a_runner_on_a_job_is_not_there_for_verification() {
        let queue = Queue::default();
        let id = submit(&queue, one(), by("k"), 0).unwrap();
        let (_, lease) = take(&queue, "r", 0).unwrap();
        assert!(!queue.ready("p", &[], 1));
        queue.complete("r", &lease, result(&id), 2).unwrap();
        assert!(queue.ready("p", &[], 3));
    }

    #[test]
    fn verification_goes_first_and_a_key_is_one_request() {
        let queue = Queue::default();
        let first = submit(&queue, one(), by("0"), 0).unwrap();
        let check = queue.submit(job(Task::Command {
            line: "x".into(),
            timeout_ms: 1,
        }));
        assert_eq!(take(&queue, "r", 1).unwrap().0.job_id, check);
        assert!(take(&queue, "r", 1).unwrap().0.job_id.starts_with("T-"));
        let other = Submitter {
            print: vec![("task", "else".into())],
            ..by("0")
        };
        let again = queue.submit_once(one(), other.clone(), JobCaps::default(), 2);
        assert_eq!(again.unwrap(), (first.clone(), true));
        let known = queue.job_of_key("p", "id", &other, 2).unwrap();
        assert_eq!((known.job_id, known.differs), (first.clone(), vec!["task"]));
        // Another identity has keys of its own.
        let ana = Submitter {
            who: "bea".into(),
            ..by("0")
        };
        assert!(queue.job_of_key("p", "id", &ana, 2).is_none());
        assert_ne!(submit(&queue, one(), ana, 3).unwrap(), first);
    }

    #[test]
    fn each_cap_is_named_and_none_says_what_the_server_holds() {
        let queue = Queue::default();
        let caps = JobCaps {
            per_identity: 2,
            per_project: 3,
            total: 4,
            ..JobCaps::default()
        };
        let ask = |project: &str, who: &str, key: &str| {
            let mut new = one();
            new.spec.project = project.into();
            let by = Submitter {
                who: who.into(),
                ..by(key)
            };
            queue.submit_once(new, by, caps, 0).map(|(id, _)| id)
        };
        let refused = |answer: Result<String>| {
            let e = answer.unwrap_err();
            assert_eq!(e.code, ErrorCode::QuotaExceeded);
            (e.details["reason"].as_str().unwrap().to_string(), e.message)
        };
        ask("p", "hub", "1").unwrap();
        ask("p", "hub", "2").unwrap();
        assert_eq!(refused(ask("p", "hub", "3")).0, "jobs_waiting_per_identity");
        // The same identity in another project has places of its own.
        ask("q", "hub", "1").unwrap();
        ask("p", "ana", "3").unwrap();
        assert_eq!(refused(ask("p", "bea", "4")).0, "jobs_waiting_per_project");
        let (reason, message) = refused(ask("r", "bea", "5"));
        assert_eq!(reason, "jobs_waiting_total");
        assert!(!message.chars().any(|c| c.is_ascii_digit()), "{message}");
        // A repeated request is still the same job.
        ask("p", "hub", "1").unwrap();
    }

    #[test]
    fn what_waiting_jobs_carry_has_a_budget_for_the_server() {
        let queue = Queue::default();
        let caps = JobCaps {
            bytes_total: 10,
            ..JobCaps::default()
        };
        let ask = |project: &str, key: &str, value: &str| {
            let mut new = one();
            new.spec.project = project.into();
            if let Task::Job(task) = &mut new.spec.task {
                task.env = vec![("A".into(), value.into())];
            }
            queue.submit_once(new, by(key), caps, 0).map(|(id, _)| id)
        };
        let first = ask("p", "1", "12345").unwrap();
        let over = ask("q", "2", "1234").unwrap_err();
        assert_eq!(over.code, ErrorCode::QuotaExceeded);
        assert_eq!(over.details["reason"], "jobs_waiting_bytes_total");
        assert!(!over.message.chars().any(|c| c.is_ascii_digit()));
        ask("q", "3", "123").unwrap();
        // A job a runner took no longer waits.
        assert_eq!(take(&queue, "r", 1).unwrap().0.job_id, first);
        ask("q", "4", "12345").unwrap();
    }
}
