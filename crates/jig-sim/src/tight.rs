//! Killing `jigd` in a tight loop while a few raw protocol clients land one tiny change after another.
//!
//! `jigd` has no hook between "blobs durable" and "record appended", so the window is hit by volume:
//! many kills at random microsecond-scale gaps, each followed by an audit of the trunk. Clients retry
//! with the same request id until they get an answer.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use jig_types::Hash;
use serde_json::json;

use crate::agent::{Journal, LandRecord, Outcome, Violations};
use crate::audit::{AuditStats, Auditor};
use crate::crash::KillOutcome;
use crate::daemon::Daemon;
use crate::rng::Rng;
use crate::rpc::Rpc;
use crate::swarm::PROJECT;
use crate::synth::{Sandbox, edit_body, generate, zone_dir};

/// How long a client keeps retrying one request before reporting a failure.
const RETRY_LIMIT: Duration = Duration::from_secs(60);

/// Size and seed of a tight-loop run.
#[derive(Debug, Clone, Copy)]
pub struct TightConfig {
    /// Raw clients landing in a loop.
    pub clients: usize,
    /// Times `jigd` is killed.
    pub kills: usize,
    /// Shortest and longest time between a restart and the next kill, in microseconds.
    pub gap_us: (u64, u64),
    /// Seed of the kill moments.
    pub seed: u64,
}

impl TightConfig {
    /// The quick version run by `cargo test --workspace`.
    pub fn quick() -> TightConfig {
        TightConfig {
            clients: 3,
            kills: 12,
            gap_us: (1_000, 150_000),
            seed: 1,
        }
    }

    /// The full version: 4 clients, 200 kills.
    pub fn full(seed: u64) -> TightConfig {
        TightConfig {
            clients: 4,
            kills: 200,
            gap_us: (1_000, 150_000),
            seed,
        }
    }
}

/// What a tight-loop run measured and found.
#[derive(Debug)]
pub struct TightReport {
    /// The configuration that was run.
    pub config: TightConfig,
    /// One entry per kill.
    pub kills: Vec<KillOutcome>,
    /// The final audit.
    pub audit: AuditStats,
    /// Requests a client had to send again after a lost connection.
    pub resends: usize,
    /// Everything that went wrong; empty for a clean run.
    pub violations: Vec<String>,
}

impl fmt::Display for TightReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let present: usize = self.kills.iter().map(|k| k.in_flight_present).sum();
        let absent: usize = self.kills.iter().map(|k| k.in_flight_absent).sum();
        let torn: u64 = self.kills.iter().map(|k| k.truncated_bytes).sum();
        writeln!(
            f,
            "tight loop: {} clients, {} kill -9, acknowledged lands={} tip=@{}, requests resent={}",
            self.config.clients,
            self.kills.len(),
            self.audit.acked_present,
            self.audit.tip,
            self.resends
        )?;
        writeln!(
            f,
            "  lands in flight at a kill: {present} complete in the trunk, {absent} absent, 0 partial; torn tail bytes cut: {torn}"
        )?;
        if !self.violations.is_empty() {
            writeln!(f, "  VIOLATIONS: {}", self.violations.len())?;
        }
        Ok(())
    }
}

/// Sends a request until some answer arrives, always with the same id; counts the resends.
fn send_until_answered(
    rpc: &Rpc,
    id: &str,
    op: &str,
    args: &serde_json::Value,
    resends: &mut usize,
) -> Option<serde_json::Value> {
    let started = Instant::now();
    loop {
        match rpc.call(id, op, args.clone()) {
            Ok(answer) => return Some(answer),
            Err(_) if started.elapsed() < RETRY_LIMIT => {
                *resends += 1;
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
}

/// One raw client: `start`, then edit its own file and land, forever, until `stop`.
///
/// `warm` counts the clients that have landed once, so kills only begin when every client is working.
fn client(
    rpc: &Rpc,
    id: usize,
    journal: &Journal,
    violations: &Violations,
    stop: &AtomicBool,
    warm: &AtomicUsize,
) -> usize {
    let mut resends = 0;
    let task = format!("tight-{id}");
    let agent = format!("raw-{id}");
    let started = send_until_answered(
        rpc,
        &format!("tight-start-{id}"),
        "start",
        &json!({"project": PROJECT, "task": task, "agent": agent}),
        &mut resends,
    );
    let (Some(folder), Some(path)) = (
        started
            .as_ref()
            .and_then(|r| r["result"]["folder"].as_str()),
        started.as_ref().and_then(|r| r["result"]["path"].as_str()),
    ) else {
        violations.push(format!("client {id}: start failed: {started:?}"));
        return resends;
    };
    let target = format!("{}/d0/f0.txt", zone_dir(id));
    let mut n = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let bytes = edit_body(&target, id, n, 0, ((id as u64) << 32) | n as u64);
        if std::fs::write(std::path::Path::new(path).join(&target), &bytes).is_err() {
            violations.push(format!("client {id}: cannot write {target}"));
            return resends;
        }
        let motive = format!("t{id}/n{n}");
        let expected: BTreeMap<String, Option<Hash>> =
            BTreeMap::from([(target.clone(), Some(Hash::of(&bytes)))]);
        let index = journal.begin(LandRecord {
            agent: id,
            cycle: n,
            attempt: 0,
            motive: motive.clone(),
            expected,
            outcome: Outcome::Pending,
        });
        let answer = send_until_answered(
            rpc,
            &format!("tight-land-{id}-{n}"),
            "land",
            &json!({"folder": folder, "motive": motive}),
            &mut resends,
        );
        let outcome = match &answer {
            Some(a) if a["ok"] == true && a["result"]["landed"] == true => {
                Outcome::Landed(a["result"]["tx"].as_u64().unwrap_or(0))
            }
            Some(a) if a["ok"] == true => {
                violations.push(format!("client {id} land {n}: nothing to land: {a}"));
                Outcome::AlreadyIn
            }
            Some(a) => {
                violations.push(format!("client {id} land {n} was refused: {a}"));
                Outcome::Rejected
            }
            None => {
                violations.push(format!(
                    "client {id} land {n}: no answer for {RETRY_LIMIT:?}"
                ));
                Outcome::Unknown
            }
        };
        journal.finish(index, outcome.clone());
        if n == 0 {
            warm.fetch_add(1, Ordering::Relaxed);
        }
        if matches!(outcome, Outcome::Unknown | Outcome::Rejected) {
            return resends;
        }
        n += 1;
    }
    resends
}

/// Runs the tight loop. Violations are returned in the report, not raised.
pub fn run(config: TightConfig) -> TightReport {
    let sandbox = Sandbox::new();
    let initial = generate(&sandbox.src());
    let mut daemon = Daemon::start(
        &sandbox.home(),
        &sandbox.work(),
        Some(&sandbox.user_home()),
        &sandbox.scratch().join("jigd.err"),
    );
    let rpc = daemon.rpc();
    let imported = rpc.ok(
        "import",
        json!({"project": PROJECT, "dir": sandbox.src(), "template": true}),
    );
    assert_eq!(imported["files"], initial.len());

    let journal = Journal::default();
    let violations = Violations::default();
    let stop = AtomicBool::new(false);
    let warm = AtomicUsize::new(0);
    let mut auditor = Auditor::new(initial);
    let mut rng = Rng::new(config.seed ^ 0x7167);
    let mut kills = Vec::new();
    let mut problems = Vec::new();
    let resends: usize = thread::scope(|s| {
        let handles: Vec<_> = (0..config.clients)
            .map(|id| {
                let (rpc, journal, violations, stop, warm) =
                    (&rpc, &journal, &violations, &stop, &warm);
                s.spawn(move || client(rpc, id, journal, violations, stop, warm))
            })
            .collect();
        while warm.load(Ordering::Relaxed) < config.clients
            && handles.iter().all(|h| !h.is_finished())
        {
            thread::sleep(Duration::from_millis(10));
        }
        for kill in 0..config.kills {
            thread::sleep(Duration::from_micros(
                rng.range(config.gap_us.0, config.gap_us.1 + 1),
            ));
            daemon.kill9();
            let snapshot = journal.snapshot();
            let (audit, found, truncated) = auditor.audit_home(&sandbox.home(), PROJECT, &snapshot);
            problems.extend(
                found
                    .into_iter()
                    .map(|p| format!("after kill {}: {p}", kill + 1)),
            );
            let pending: Vec<_> = snapshot
                .iter()
                .filter(|r| r.outcome == Outcome::Pending)
                .collect();
            let present = pending
                .iter()
                .filter(|r| auditor.tx_of(&r.motive).is_some())
                .count();
            kills.push(KillOutcome {
                tip: audit.tip,
                in_flight_present: present,
                in_flight_absent: pending.len() - present,
                truncated_bytes: truncated,
            });
            daemon.restart();
        }
        stop.store(true, Ordering::Relaxed);
        handles
            .into_iter()
            .map(|h| h.join().expect("a client thread panicked"))
            .sum()
    });
    problems.extend(violations.all());
    let records = journal.snapshot();
    daemon.kill9();
    let (audit, found, _) = auditor.audit_home(&sandbox.home(), PROJECT, &records);
    problems.extend(found);
    if daemon.stderr_text().contains("panicked") {
        problems.push(format!("jigd panicked: {}", daemon.stderr_text()));
    }
    TightReport {
        config,
        kills,
        audit,
        resends,
        violations: problems,
    }
}

/// Panics with the whole report when anything is wrong.
pub fn assert_clean(report: &TightReport) {
    assert!(
        report.violations.is_empty(),
        "{report}\n{} violations, first ones:\n{}",
        report.violations.len(),
        report
            .violations
            .iter()
            .take(40)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
