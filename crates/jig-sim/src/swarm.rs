//! The simulated swarm: many agents landing at once on one project.

use std::fmt;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

use crate::agent::{
    AgentSettings, AgentStats, Journal, LandRecord, Outcome, Plan, Shared, Violations, run_agent,
};
use crate::audit::{AuditStats, Auditor};
use crate::cmd::Jig;
use crate::daemon::Daemon;
use crate::stats::Latencies;
use crate::synth::{Sandbox, generate};

/// The name of the simulated project.
pub const PROJECT: &str = "sim";

/// How the simulated project's `check` and batch settings are tuned (default: instant check, the
/// server's own batch defaults).
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    /// Milliseconds the `check` command takes (it also counts its runs).
    pub check_ms: u64,
    /// `[batch] window_ms`.
    pub window_ms: u64,
    /// `[batch] max_size`.
    pub max_size: usize,
}

impl Tuning {
    /// The `jig.toml` of the simulated project with these settings; `counter` is where each run
    /// of `check` appends a line.
    pub fn jig_toml(&self, counter: &std::path::Path) -> String {
        format!(
            "[commands]\ncheck = \"echo run >> {}; sleep {:.3}\"\ntest = \"true\"\n\n[batch]\nwindow_ms = {}\nmax_size = {}\n\n[resources]\nport_base = 30000\n",
            counter.display(),
            self.check_ms as f64 / 1000.0,
            self.window_ms,
            self.max_size
        )
    }
}

/// Size and seed of a swarm run.
#[derive(Debug, Clone, Copy)]
pub struct SwarmConfig {
    /// Concurrent agents (at most 50: one private zone each).
    pub agents: usize,
    /// `start`, edit, `land`, `release` cycles per agent.
    pub cycles: usize,
    /// Seed of the agents' choices.
    pub seed: u64,
    /// Slow `check` and batch settings; `None` keeps the project as generated.
    pub tuning: Option<Tuning>,
}

impl SwarmConfig {
    /// The quick version run by `cargo test --workspace`.
    pub fn quick() -> SwarmConfig {
        SwarmConfig {
            agents: 10,
            cycles: 2,
            seed: 1,
            tuning: None,
        }
    }

    /// The full version: 50 agents, 5 cycles each.
    pub fn full(seed: u64) -> SwarmConfig {
        SwarmConfig {
            agents: 50,
            cycles: 5,
            seed,
            tuning: None,
        }
    }
}

/// What a swarm run measured and found.
#[derive(Debug)]
pub struct SwarmReport {
    /// The configuration that was run.
    pub config: SwarmConfig,
    /// Wall-clock time of the agent phase.
    pub wall: Duration,
    /// Totals of every agent.
    pub totals: AgentStats,
    /// What the audit counted.
    pub audit: AuditStats,
    /// Folders the server created.
    pub folders: usize,
    /// How many times the project's `check` ran (counted by the command itself; 0 when untuned).
    pub check_runs: usize,
    /// How long the server itself took per operation (its `activity.log`), without the time the
    /// client processes spent waiting for a CPU: the number to read when the machine is saturated.
    pub server_side: Latencies,
    /// CPU seconds (user + system) the server used over the whole run, import included.
    pub server_cpu_s: f64,
    /// Resident memory of the server at the end of the run (MiB).
    pub server_rss_mb: f64,
    /// Everything that went wrong; empty for a clean run.
    pub violations: Vec<String>,
}

impl SwarmReport {
    /// Successful lands per second over the agent phase.
    pub fn throughput(&self) -> f64 {
        self.totals.landed as f64 / self.wall.as_secs_f64()
    }
}

impl fmt::Display for SwarmReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let t = &self.totals;
        writeln!(
            f,
            "swarm: {} agents x {} cycles in {:.1} s -> {:.2} lands/s",
            self.config.agents,
            self.config.cycles,
            self.wall.as_secs_f64(),
            self.throughput()
        )?;
        writeln!(
            f,
            "  landed={} conflicts={} resolves={} gave_up={} retries={} already_in={} folders={} verified_folders={} tip=@{}",
            t.landed,
            t.conflicts,
            t.resolves,
            t.gave_up,
            t.retries,
            t.already_in,
            self.folders,
            t.folders_verified,
            self.audit.tip
        )?;
        if self.config.tuning.is_some() {
            writeln!(f, "  check runs: {}", self.check_runs)?;
        }
        write!(f, "{}", t.latencies)?;
        writeln!(
            f,
            "  jigd: {:.1} s CPU, {:.0} MiB resident",
            self.server_cpu_s, self.server_rss_mb
        )?;
        writeln!(f, "  server side (activity.log):")?;
        write!(f, "{}", self.server_side)?;
        if !self.violations.is_empty() {
            writeln!(f, "  VIOLATIONS: {}", self.violations.len())?;
        }
        Ok(())
    }
}

/// Runs the swarm and audits the trunk. Violations are returned in the report, not raised.
pub fn run(config: SwarmConfig) -> SwarmReport {
    assert!(
        config.agents <= crate::synth::ZONES,
        "one private zone per agent"
    );
    let sandbox = Sandbox::new();
    let initial = generate(&sandbox.src());
    let counter = sandbox.scratch().join("check-runs");
    if let Some(tuning) = config.tuning {
        std::fs::write(sandbox.src().join("jig.toml"), tuning.jig_toml(&counter))
            .expect("write the tuned jig.toml");
    }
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
    assert_eq!(imported.result()["files"], initial.len());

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
    let started = Instant::now();
    let stats: Vec<AgentStats> = thread::scope(|s| {
        let handles: Vec<_> = (0..config.agents)
            .map(|id| {
                let shared = &shared;
                s.spawn(move || {
                    run_agent(
                        shared,
                        id,
                        Plan::Cycles(config.cycles),
                        config.seed,
                        AgentSettings::default(),
                    )
                })
            })
            .collect();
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
    let records = journal.snapshot();
    let mut problems = violations.all();
    problems.extend(verify_with_client(&jig, &sandbox.scratch(), &records));
    let folders = count_folders(&jig, &sandbox.scratch());
    let (server_cpu_s, server_rss_mb) = daemon.usage().unwrap_or_default();
    daemon.kill9();
    if daemon.stderr_text().contains("panicked") {
        problems.push(format!("jigd panicked: {}", daemon.stderr_text()));
    }
    let mut auditor = Auditor::new(initial);
    let (audit, audit_problems, _) = auditor.audit_home(&sandbox.home(), PROJECT, &records);
    problems.extend(audit_problems);
    let acknowledged = records
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Landed(_)))
        .count();
    if acknowledged != totals.landed {
        problems.push(format!(
            "the journal has {acknowledged} lands, the agents counted {}",
            totals.landed
        ));
    }
    if audit.tip != 1 + acknowledged as u64 {
        problems.push(format!(
            "the trunk is at @{} but {acknowledged} lands were acknowledged: records appeared or vanished",
            audit.tip
        ));
    }
    SwarmReport {
        config,
        wall,
        totals,
        audit,
        folders,
        check_runs: std::fs::read_to_string(&counter).map_or(0, |t| t.lines().count()),
        server_side: server_side_latencies(&sandbox.home()),
        server_cpu_s,
        server_rss_mb,
        violations: problems,
    }
}

/// The per-operation durations the server wrote in its `activity.log`.
pub(crate) fn server_side_latencies(home: &std::path::Path) -> Latencies {
    const OPS: [&str; 8] = [
        "start", "land", "sync", "release", "resolve", "export", "photo", "status",
    ];
    let mut latencies = Latencies::default();
    let text = std::fs::read_to_string(home.join("activity.log")).unwrap_or_default();
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let (Some(op), Some(ms)) = (event["op"].as_str(), event["ms"].as_f64()) else {
            continue;
        };
        if let Some(known) = OPS.iter().find(|known| **known == op) {
            latencies.record_ms(known, ms);
        }
    }
    latencies
}

/// Reads every acknowledged land back through the real client: `jig cat` must give the content
/// hash the agent wrote at that transaction (a deleted file must not exist).
pub(crate) fn verify_with_client(
    jig: &Jig,
    cwd: &std::path::Path,
    records: &[LandRecord],
) -> Vec<String> {
    let checks: Vec<(u64, &str, Option<String>)> = records
        .iter()
        .filter_map(|r| match r.outcome {
            Outcome::Landed(tx) => Some((tx, r)),
            _ => None,
        })
        .flat_map(|(tx, r)| {
            r.expected
                .iter()
                .map(move |(p, h)| (tx, p.as_str(), h.map(|h| h.to_hex())))
        })
        .collect();
    let workers = 8;
    let chunk = checks.len().div_ceil(workers).max(1);
    thread::scope(|s| {
        let handles: Vec<_> = checks
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || {
                    let mut problems = Vec::new();
                    for (tx, path, expected) in part {
                        let at = format!("@{tx}");
                        let out = jig.run(cwd, &["cat", "--json", "--project", PROJECT, &at, path]);
                        match expected {
                            Some(hash) => {
                                if out.code != 0 || out.result()["hash"] != hash.as_str() {
                                    problems.push(format!(
                                        "jig cat {at} {path}: expected {hash}, got code {} {}",
                                        out.code,
                                        out.stdout.trim()
                                    ));
                                }
                            }
                            None => {
                                if out.code == 0 {
                                    problems.push(format!(
                                        "jig cat {at} {path}: a deleted file still exists"
                                    ));
                                }
                            }
                        }
                    }
                    problems
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("a verifier panicked"))
            .collect()
    })
}

fn count_folders(jig: &Jig, cwd: &std::path::Path) -> usize {
    let out = jig.run(cwd, &["folders", "--json", "--project", PROJECT]);
    out.result()["folders"].as_array().map_or(0, Vec::len)
}

/// Shorthand used by the quick and full tests: panics with the whole report when anything is wrong.
pub fn assert_clean(report: &SwarmReport) {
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
