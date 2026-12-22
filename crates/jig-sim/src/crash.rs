//! The crash storm: agents land continuously while `jigd` is killed with `SIGKILL` at random moments.
//!
//! After every kill the trunk is opened directly (the server is dead, so its lock is free) and audited
//! against what the agents were told; then the server is restarted on the same home and the agents,
//! whose `jig` clients retry with the same request id, carry on.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::agent::{
    AgentSettings, AgentStats, Journal, Outcome, Plan, Shared, Violations, run_agent,
};
use crate::audit::{AuditStats, Auditor};
use crate::cmd::Jig;
use crate::daemon::Daemon;
use crate::rng::Rng;
use crate::swarm::{PROJECT, verify_with_client};
use crate::synth::{Sandbox, generate};

/// Size and seed of a crash run.
#[derive(Debug, Clone, Copy)]
pub struct CrashConfig {
    /// Concurrent agents.
    pub agents: usize,
    /// Times `jigd` is killed.
    pub kills: usize,
    /// Cycles every agent does at least (it keeps going until the last kill).
    pub min_cycles: usize,
    /// Shortest and longest time between a restart and the next kill, in milliseconds.
    pub gap_ms: (u64, u64),
    /// Seed of the agents' choices and of the kill moments.
    pub seed: u64,
}

impl CrashConfig {
    /// The quick version run by `cargo test --workspace`.
    pub fn quick() -> CrashConfig {
        CrashConfig {
            agents: 8,
            kills: 5,
            min_cycles: 2,
            gap_ms: (150, 700),
            seed: 1,
        }
    }

    /// The full version: 20 agents, 30 kills.
    pub fn full(seed: u64) -> CrashConfig {
        CrashConfig {
            agents: 20,
            kills: 30,
            min_cycles: 3,
            gap_ms: (100, 1500),
            seed,
        }
    }
}

/// What happened at one kill.
#[derive(Debug, Clone, Copy)]
pub struct KillOutcome {
    /// Trunk tip found after the kill.
    pub tip: u64,
    /// Lands that were in flight (no answer yet) and are in the trunk, complete.
    pub in_flight_present: usize,
    /// Lands that were in flight and left nothing in the trunk.
    pub in_flight_absent: usize,
    /// Bytes of torn log tail recovery cut off.
    pub truncated_bytes: u64,
}

/// What a crash run measured and found.
#[derive(Debug)]
pub struct CrashReport {
    /// The configuration that was run.
    pub config: CrashConfig,
    /// Wall-clock time of the whole run.
    pub wall: Duration,
    /// Totals of every agent.
    pub totals: AgentStats,
    /// One entry per kill.
    pub kills: Vec<KillOutcome>,
    /// The final audit.
    pub audit: AuditStats,
    /// Everything that went wrong; empty for a clean run.
    pub violations: Vec<String>,
}

impl fmt::Display for CrashReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let present: usize = self.kills.iter().map(|k| k.in_flight_present).sum();
        let absent: usize = self.kills.iter().map(|k| k.in_flight_absent).sum();
        let torn: u64 = self.kills.iter().map(|k| k.truncated_bytes).sum();
        writeln!(
            f,
            "crash: {} agents, {} kill -9 in {:.1} s",
            self.config.agents,
            self.kills.len(),
            self.wall.as_secs_f64()
        )?;
        writeln!(
            f,
            "  acknowledged lands={} (all present) tip=@{} conflicts={} gave_up={} client retries={}",
            self.audit.acked_present,
            self.audit.tip,
            self.totals.conflicts,
            self.totals.gave_up,
            self.totals.retries
        )?;
        writeln!(
            f,
            "  lands in flight at a kill: {present} complete in the trunk, {absent} absent, 0 partial; torn tail bytes cut: {torn}"
        )?;
        writeln!(
            f,
            "  unanswered lands at the end: {} present, {} absent; resolves retried into a closed conflict: {}",
            self.audit.unacked_present, self.audit.unacked_absent, self.totals.resolve_replays
        )?;
        if !self.violations.is_empty() {
            writeln!(f, "  VIOLATIONS: {}", self.violations.len())?;
        }
        Ok(())
    }
}

/// Runs the storm. Violations are returned in the report, not raised.
pub fn run(config: CrashConfig) -> CrashReport {
    let sandbox = Sandbox::new();
    let initial = generate(&sandbox.src());
    let user = sandbox.user_home();
    let mut daemon = Daemon::start(
        &sandbox.home(),
        &sandbox.work(),
        Some(&user),
        &sandbox.scratch().join("jigd.err"),
    );
    let jig = Jig::new(&sandbox.home(), Some(&user));
    let src = sandbox.src().to_string_lossy().into_owned();
    let imported = jig.run(
        &sandbox.scratch(),
        &["import", "--json", "--project", PROJECT, "--template", &src],
    );
    assert_eq!(imported.code, 0, "import failed: {}", imported.stdout);

    let journal = Journal::default();
    let violations = Violations::default();
    let stop = AtomicBool::new(false);
    let scratch = sandbox.scratch();
    let shared = Shared {
        jig: &jig,
        project: PROJECT,
        journal: &journal,
        violations: &violations,
        scratch: &scratch,
        stop: &stop,
    };
    let settings = AgentSettings::default();
    let mut auditor = Auditor::new(initial);
    let mut rng = Rng::new(config.seed ^ 0xC0FFEE);
    let mut kills = Vec::new();
    let mut problems = Vec::new();
    let started = Instant::now();
    let stats: Vec<AgentStats> = thread::scope(|s| {
        let handles: Vec<_> = (0..config.agents)
            .map(|id| {
                let shared = &shared;
                s.spawn(move || {
                    run_agent(
                        shared,
                        id,
                        Plan::UntilStopped {
                            min_cycles: config.min_cycles,
                        },
                        config.seed,
                        settings,
                    )
                })
            })
            .collect();
        for kill in 0..config.kills {
            let gap = rng.range(config.gap_ms.0, config.gap_ms.1 + 1);
            thread::sleep(Duration::from_millis(gap));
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
            .map(|h| h.join().expect("an agent thread panicked"))
            .collect()
    });
    let wall = started.elapsed();

    let mut totals = AgentStats::default();
    for s in stats {
        totals.absorb(s);
    }
    problems.extend(violations.all());
    let records = journal.snapshot();
    problems.extend(verify_with_client(&jig, &sandbox.scratch(), &records));
    daemon.kill9();
    let (audit, found, _) = auditor.audit_home(&sandbox.home(), PROJECT, &records);
    problems.extend(found);
    if let Some(open) = records.iter().find(|r| r.outcome == Outcome::Pending) {
        problems.push(format!("{} never got an outcome", open.motive));
    }
    if daemon.stderr_text().contains("panicked") {
        problems.push(format!("jigd panicked: {}", daemon.stderr_text()));
    }
    if daemon.starts() != config.kills + 1 {
        problems.push(format!(
            "jigd started {} times for {} kills",
            daemon.starts(),
            config.kills
        ));
    }
    CrashReport {
        config,
        wall,
        totals,
        kills,
        audit,
        violations: problems,
    }
}

/// Panics with the whole report when anything is wrong.
pub fn assert_clean(report: &CrashReport) {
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
