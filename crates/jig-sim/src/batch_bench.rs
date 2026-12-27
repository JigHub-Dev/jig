//! Batch entry measured with real processes (contract F2 §B): the swarm and the owner's case, each
//! with batches and without them, with a `check` that takes a real amount of time.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::cmd::Jig;
use crate::daemon::Daemon;
use crate::stats::{Latencies, Summary};
use crate::swarm::{PROJECT, SwarmConfig, SwarmReport, Tuning, run};
use crate::synth::{Sandbox, generate, zone_dir};

/// Batches off: every change is its own batch (a window of nothing, one change at a time).
pub fn without_batches(check_ms: u64) -> Tuning {
    Tuning {
        check_ms,
        window_ms: 0,
        max_size: 1,
    }
}

/// The server's batch defaults (50 ms window, up to 32 changes).
pub fn with_batches(check_ms: u64) -> Tuning {
    Tuning {
        check_ms,
        window_ms: 50,
        max_size: 32,
    }
}

/// Batches by queue alone: no window, but whatever waits while a check runs enters together.
pub fn queue_only(check_ms: u64) -> Tuning {
    Tuning {
        check_ms,
        window_ms: 0,
        max_size: 32,
    }
}

/// The swarm with a slow `check` under the given tuning.
pub fn swarm(agents: usize, cycles: usize, seed: u64, tuning: Tuning) -> SwarmReport {
    run(SwarmConfig {
        agents,
        cycles,
        seed,
        tuning: Some(tuning),
    })
}

/// What the owner's case measured: `n` changes waiting at the same moment.
#[derive(Debug)]
pub struct OwnerReport {
    /// The tuning that was run.
    pub tuning: Tuning,
    /// Changes landed at once.
    pub agents: usize,
    /// From the moment all `jig land` were released until the last one answered.
    pub wall: Duration,
    /// Runs of `check`.
    pub check_runs: usize,
    /// Lands answered `@N`.
    pub landed: usize,
    /// How long each `jig land` took, seen by its client.
    pub land: Option<Summary>,
    /// The trunk number at the end.
    pub tip: u64,
    /// Problems found; empty for a clean run.
    pub violations: Vec<String>,
}

impl fmt::Display for OwnerReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "owner case: {} lands at once, check {} ms, window {} ms, max {}: all in after {:.2} s, {} check runs, landed {}, tip @{}",
            self.agents,
            self.tuning.check_ms,
            self.tuning.window_ms,
            self.tuning.max_size,
            self.wall.as_secs_f64(),
            self.check_runs,
            self.landed,
            self.tip
        )?;
        if let Some(l) = &self.land {
            writeln!(f, "  land {l}")?;
        }
        for v in &self.violations {
            writeln!(f, "  VIOLATION: {v}")?;
        }
        Ok(())
    }
}

/// `n` agents each change a file of their own zone and `jig land` at the same moment.
pub fn owner_case(n: usize, tuning: Tuning) -> OwnerReport {
    let sandbox = Sandbox::new();
    let initial = generate(&sandbox.src());
    let counter = sandbox.scratch().join("check-runs");
    std::fs::write(sandbox.src().join("jig.toml"), tuning.jig_toml(&counter))
        .expect("write the tuned jig.toml");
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
    let scratch = sandbox.scratch();
    let violations = Mutex::new(Vec::<String>::new());
    let problem = |m: String| violations.lock().unwrap_or_else(|e| e.into_inner()).push(m);

    // Every agent has a folder with its change written, then all of them land together.
    let folders: Vec<(usize, PathBuf)> = thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|id| {
                let (jig, scratch) = (jig.as_agent(&format!("agent-{id:02}")), &scratch);
                s.spawn(move || {
                    let out = jig.run(
                        scratch,
                        &[
                            "start",
                            "--json",
                            "--project",
                            PROJECT,
                            &format!("tarea {id}"),
                        ],
                    );
                    assert_eq!(out.code, 0, "start failed: {}", out.stdout);
                    let path = PathBuf::from(out.result()["path"].as_str().expect("path"));
                    let file = path.join(zone_dir(id)).join("d0/f0.txt");
                    std::fs::write(&file, format!("cambio del agente {id}\n")).expect("edit");
                    (id, path)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let barrier = Barrier::new(n + 1);
    let mut latencies = Latencies::default();
    let mut landed = 0usize;
    let wall = thread::scope(|s| {
        let handles: Vec<_> = folders
            .iter()
            .map(|(id, path)| {
                let jig = jig.as_agent(&format!("agent-{id:02}"));
                let (barrier, problem) = (&barrier, &problem);
                s.spawn(move || {
                    barrier.wait();
                    let out = jig.run(path, &["land", "--json", &format!("cambio {id}")]);
                    if out.code != 0 {
                        problem(format!("agent {id}: land failed: {}", out.stdout.trim()));
                    }
                    out
                })
            })
            .collect();
        barrier.wait();
        let started = Instant::now();
        let outs: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let wall = started.elapsed();
        for out in outs {
            latencies.record("land", out.elapsed);
            if out.code == 0 && out.result()["landed"] == true {
                landed += 1;
            }
        }
        wall
    });
    let tip = jig
        .run(&scratch, &["log", "--json", "--project", PROJECT])
        .result()["tip"]
        .as_u64()
        .unwrap_or(0);
    if tip != 1 + n as u64 {
        problem(format!("the trunk is at @{tip}, expected @{}", 1 + n));
    }
    daemon.kill9();
    OwnerReport {
        tuning,
        agents: n,
        wall,
        check_runs: std::fs::read_to_string(&counter).map_or(0, |t| t.lines().count()),
        landed,
        land: latencies.summary("land"),
        tip,
        violations: violations.into_inner().unwrap_or_else(|e| e.into_inner()),
    }
}

/// What [`land_loop`] measured.
#[derive(Debug)]
pub struct LoopReport {
    /// Agents landing over and over.
    pub agents: usize,
    /// Lands answered `@N`.
    pub landed: usize,
    /// From the first edit to the last answer.
    pub wall: Duration,
    /// Runs of `check`: one per batch in a clean run, and each batch is one durable write of the log.
    pub batches: usize,
    /// How long each `jig land` took, seen by its client.
    pub land: Summary,
}

impl LoopReport {
    /// One line that a script can compare.
    pub fn line(&self, name: &str) -> String {
        format!(
            "RESULT {name}: {:.2} lands/s, {:.2} changes/batch, {:.3} batches/change, land p50 {:.1} ms p90 {:.1} ms (n={})",
            self.landed as f64 / self.wall.as_secs_f64(),
            self.landed as f64 / self.batches.max(1) as f64,
            self.batches as f64 / self.landed.max(1) as f64,
            self.land.p50,
            self.land.p90,
            self.landed
        )
    }
}

/// `agents` agents, each on a folder of its own, edit a file and `jig land` `lands` times, pausing
/// up to `think_ms` (a fixed pseudorandom schedule) before each. All start together.
pub fn land_loop(
    agents: usize,
    lands: usize,
    think_ms: u64,
    settle_ms: u64,
    tuning: Tuning,
) -> LoopReport {
    let sandbox = Sandbox::new();
    generate(&sandbox.src());
    let counter = sandbox.scratch().join("check-runs");
    std::fs::write(sandbox.src().join("jig.toml"), tuning.jig_toml(&counter))
        .expect("write the tuned jig.toml");
    let user = sandbox.user_home();
    let mut daemon = Daemon::start(
        &sandbox.home(),
        &sandbox.work(),
        Some(&user),
        &sandbox.scratch().join("jigd.err"),
    );
    let jig = Jig::new(&sandbox.home(), Some(&user));
    let src = sandbox.src().to_string_lossy().into_owned();
    let scratch = sandbox.scratch();
    let imported = jig.run(
        &scratch,
        &["import", "--json", "--project", PROJECT, "--template", &src],
    );
    assert_eq!(imported.code, 0, "import failed: {}", imported.stdout);
    let folders: Vec<PathBuf> = (0..agents)
        .map(|id| {
            let out = jig.as_agent(&format!("agent-{id:02}")).run(
                &scratch,
                &["start", "--json", "--project", PROJECT, "tarea"],
            );
            assert_eq!(out.code, 0, "start failed: {}", out.stdout);
            PathBuf::from(out.result()["path"].as_str().expect("path"))
        })
        .collect();
    let barrier = Barrier::new(agents + 1);
    let mut latencies = Latencies::default();
    let wall = thread::scope(|s| {
        let handles: Vec<_> = folders
            .iter()
            .enumerate()
            .map(|(id, path)| {
                let jig = jig.as_agent(&format!("agent-{id:02}"));
                let barrier = &barrier;
                s.spawn(move || {
                    let mut seed = id as u64 + 1;
                    barrier.wait();
                    (0..lands)
                        .map(|i| {
                            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                            let pause = (seed >> 33) % (think_ms + 1) + settle_ms;
                            thread::sleep(Duration::from_millis(pause));
                            let file = path.join(zone_dir(id)).join("d0/f0.txt");
                            std::fs::write(&file, format!("agente {id}, cambio {i}\n"))
                                .expect("edit");
                            let out = jig.run(path, &["land", "--json", &format!("cambio {i}")]);
                            assert_eq!(out.code, 0, "land failed: {}", out.stdout);
                            out.elapsed
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        barrier.wait();
        let started = Instant::now();
        for h in handles {
            for elapsed in h.join().expect("an agent thread panicked") {
                latencies.record("land", elapsed);
            }
        }
        started.elapsed()
    });
    daemon.kill9();
    LoopReport {
        agents,
        landed: agents * lands,
        wall,
        batches: std::fs::read_to_string(&counter).map_or(0, |t| t.lines().count()),
        land: latencies.summary("land").expect("lands were measured"),
    }
}
