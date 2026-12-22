//! The queue of `land`s and the batches in flight (petition P4.3): who waits, which batch is being
//! entered and in which phase, and how the last batches ended. All of it lives in memory next to the
//! queue itself; reading it takes only the short lock of the view, never the merge, so it does not
//! slow a `land` down.

use std::collections::VecDeque;

use serde_json::{Value, json};

use crate::batch::{Batcher, Job, Outcome};
use crate::project::Project;
use crate::util::{Result, lock, now_ms};

/// How many finished batches `queue` remembers.
pub(crate) const RECENT: usize = 50;

/// A `land` that waits.
#[derive(Debug)]
pub(crate) struct Waiting {
    pub folder: String,
    pub agent: String,
    pub model: Option<String>,
    pub task: String,
    pub paths: Vec<String>,
    pub since_ms: u64,
    pub responsible: Option<jig_types::Responsible>,
}

/// How one member of a batch ended.
#[derive(Debug, Clone)]
pub(crate) struct MemberOutcome {
    /// `entered`, `empty`, `conflict`, `check_failed` or `refused`.
    pub outcome: &'static str,
    pub tx: Option<u64>,
}

impl MemberOutcome {
    pub(crate) fn of(verdict: &Result<Outcome>) -> MemberOutcome {
        match verdict {
            Ok(Outcome::Landed(l)) => MemberOutcome {
                outcome: "entered",
                tx: Some(l.tx),
            },
            Ok(Outcome::Empty) => MemberOutcome {
                outcome: "empty",
                tx: None,
            },
            Err(e) => MemberOutcome {
                outcome: match e.code {
                    jig_types::ErrorCode::Conflict => "conflict",
                    jig_types::ErrorCode::CheckFailed => "check_failed",
                    _ => "refused",
                },
                tx: None,
            },
        }
    }
}

#[derive(Debug)]
struct Running {
    batch_id: u64,
    started_ms: u64,
    phase: &'static str,
    members: Vec<(String, String, String, Option<jig_types::Responsible>)>,
}

/// What `queue` reads.
#[derive(Debug, Default)]
pub(crate) struct QueueView {
    running: Option<Running>,
    recent: VecDeque<Value>,
    last_id: u64,
}

impl Batcher {
    /// A batch id: the milliseconds when it started, made strictly increasing (so it is unique and
    /// stays ordered across restarts, as long as the clock does not go back).
    pub(crate) fn next_batch_id(&self) -> u64 {
        let mut v = lock(&self.view);
        v.last_id = now_ms().max(v.last_id + 1);
        v.last_id
    }

    pub(crate) fn view_start(&self, batch_id: u64, jobs: &[Job]) {
        lock(&self.view).running = Some(Running {
            batch_id,
            started_ms: now_ms(),
            phase: "merge",
            members: jobs
                .iter()
                .map(|j| {
                    (
                        j.author.agent.clone(),
                        j.folder.clone(),
                        j.task.clone(),
                        j.author.responsible.clone(),
                    )
                })
                .collect(),
        });
    }

    pub(crate) fn view_phase(&self, phase: &'static str) {
        if let Some(r) = lock(&self.view).running.as_mut() {
            r.phase = phase;
        }
    }

    /// The batch ended: it moves from `running` to `recent`.
    pub(crate) fn view_finish(&self, outcomes: &[Option<MemberOutcome>]) {
        let mut v = lock(&self.view);
        let Some(run) = v.running.take() else {
            return;
        };
        let members: Vec<Value> = run
            .members
            .iter()
            .zip(outcomes)
            .map(|((agent, folder, task, responsible), o)| {
                let (outcome, tx) = o.as_ref().map_or(("refused", None), |o| (o.outcome, o.tx));
                json!({"agent": agent, "folder": folder, "task": task, "responsible": responsible, "outcome": outcome, "tx": tx})
            })
            .collect();
        let txs: Vec<u64> = members.iter().filter_map(|m| m["tx"].as_u64()).collect();
        let outcome = if !txs.is_empty() {
            "entered"
        } else if members.iter().any(|m| m["outcome"] == "conflict") {
            "conflict"
        } else if members.iter().any(|m| m["outcome"] == "check_failed") {
            "check_failed"
        } else {
            "refused"
        };
        v.recent.push_back(json!({
            "batch_id": run.batch_id,
            "started_ms": run.started_ms,
            "took_ms": now_ms().saturating_sub(run.started_ms),
            "size": members.len(),
            "txs": txs,
            "outcome": outcome,
            "members": members,
        }));
        while v.recent.len() > RECENT {
            v.recent.pop_front();
        }
    }
}

impl Project {
    /// `queue(project)`: `{waiting, running, recent}`.
    pub(crate) fn queue_op(&self) -> Result<Value> {
        let zones = self
            .cfg_cached()
            .ok()
            .and_then(|c| c.approval.compiled().ok())
            .unwrap_or_default();
        let waiting: Vec<Value> = self
            .batcher
            .waiting()
            .into_iter()
            .map(|w| {
                let hit: Vec<&str> = zones
                    .iter()
                    .filter(|(_, globs)| w.paths.iter().any(|p| globs.iter().any(|g| g.matches(p))))
                    .map(|(name, _)| name.as_str())
                    .collect();
                json!({
                    "agent": w.agent, "model": w.model, "folder": w.folder, "id": w.folder, "task": w.task,
                    "since_ms": w.since_ms, "files": w.paths.len(), "zones": hit,
                    "responsible": w.responsible,
                })
            })
            .collect();
        let v = lock(&self.batcher.view);
        let running = v.running.as_ref().map(|r| {
            json!({
                "batch_id": r.batch_id,
                "started_ms": r.started_ms,
                "elapsed_ms": now_ms().saturating_sub(r.started_ms),
                "phase": r.phase,
                "members": r.members.iter().map(|(agent, folder, task, responsible)| json!({"agent": agent, "folder": folder, "task": task, "responsible": responsible})).collect::<Vec<_>>(),
            })
        });
        let recent: Vec<&Value> = v.recent.iter().rev().collect();
        Ok(json!({
            "project": self.name,
            "tip": self.store.tip().0,
            "waiting": waiting,
            "running": running,
            "recent": recent,
        }))
    }
}
