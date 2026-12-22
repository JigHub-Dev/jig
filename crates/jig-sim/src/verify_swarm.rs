//! The swarm with tests that break (contract F4 §11.8): agents land changes at once, a share of them
//! breaks the battery, and the verifier finds, reverts or reports them. Measures how long the trunk
//! stayed broken and how many battery runs it took against testing every change before it enters.

use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::daemon::Daemon;
use crate::rng::Rng;
use crate::rpc::Rpc;
use crate::synth::Sandbox;

const PROJECT: &str = "sim";

/// Size, breakage rate and battery duration of a run.
#[derive(Debug, Clone, Copy)]
pub struct VerifySwarmConfig {
    /// Concurrent agents.
    pub agents: usize,
    /// Changes each agent lands.
    pub cycles: usize,
    /// Percentage of changes that break the battery.
    pub break_percent: u64,
    /// Milliseconds one battery run takes.
    pub test_ms: u64,
    /// Seed of the agents' choices.
    pub seed: u64,
}

/// What a run measured.
#[derive(Debug, Clone)]
pub struct VerifySwarmReport {
    /// The configuration.
    pub config: VerifySwarmConfig,
    /// Changes that entered the trunk (fixes included).
    pub entered: usize,
    /// Of them, the ones that break the battery.
    pub broken_entered: usize,
    /// Reversions the server added.
    pub reverted: usize,
    /// Incidents opened.
    pub incidents: u64,
    /// Failures that passed on the repeat.
    pub flaky: u64,
    /// Battery runs the verifier made (searches and repeats included).
    pub runs: usize,
    /// Runs of "test every change before it enters": one per change.
    pub baseline_runs: usize,
    /// Wall time of the landing phase.
    pub landing_wall: Duration,
    /// Time until the trunk was verified green and quiet again.
    pub settle_wall: Duration,
    /// The least time the baseline needs just to run its tests one after another.
    pub baseline_serial: Duration,
    /// Milliseconds from a broken change entering to the first failing run, per broken change.
    pub detect_ms: Vec<u64>,
    /// Milliseconds from a broken change entering to its reversion, per reverted change.
    pub revert_ms: Vec<u64>,
    /// Total milliseconds the trunk was broken (server's own account).
    pub broken_total_ms: u64,
    /// Whether the final green tree has no broken change and the green is the tip.
    pub clean: bool,
    /// Everything that went wrong.
    pub violations: Vec<String>,
}

fn pct(v: &[u64], p: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    let mut s = v.to_vec();
    s.sort_unstable();
    s[((s.len() - 1) as f64 * p).round() as usize]
}

impl fmt::Display for VerifySwarmReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = &self.config;
        writeln!(
            f,
            "{} agentes x {} cambios, {} % rompen, batería {} ms",
            c.agents, c.cycles, c.break_percent, c.test_ms
        )?;
        writeln!(
            f,
            "entraron {} cambios ({} rotos); revertidos {}; incidentes {}; inestables {}",
            self.entered, self.broken_entered, self.reverted, self.incidents, self.flaky
        )?;
        writeln!(
            f,
            "corridas del verificador {} frente a {} de probar cada cambio antes de entrar",
            self.runs, self.baseline_runs
        )?;
        writeln!(
            f,
            "entrada de todos: {:.1} s (probando antes de entrar, en serie, al menos {:.1} s); verde y quieto {:.1} s después",
            self.landing_wall.as_secs_f64(),
            self.baseline_serial.as_secs_f64(),
            self.settle_wall.as_secs_f64()
        )?;
        writeln!(
            f,
            "hasta detectar: mediana {} ms, p95 {} ms ({} cambios)",
            pct(&self.detect_ms, 0.5),
            pct(&self.detect_ms, 0.95),
            self.detect_ms.len()
        )?;
        writeln!(
            f,
            "hasta revertir: mediana {} ms, p95 {} ms ({} cambios)",
            pct(&self.revert_ms, 0.5),
            pct(&self.revert_ms, 0.95),
            self.revert_ms.len()
        )?;
        writeln!(
            f,
            "tronco roto en total: {} ms; limpio: {}",
            self.broken_total_ms, self.clean
        )?;
        for v in &self.violations {
            writeln!(f, "VIOLACIÓN: {v}")?;
        }
        Ok(())
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, text).expect("write");
}

/// A change an agent landed: where, and whether it breaks the battery.
#[derive(Debug, Clone)]
struct Landed {
    tx: u64,
    file: String,
    bad: bool,
    fixed: bool,
}

fn call(rpc: &Rpc, op: &str, args: Value) -> Value {
    for attempt in 0..6 {
        let id = format!("vs-{op}-{}", crate::rpc::unique());
        let r = rpc
            .call(&id, op, args.clone())
            .unwrap_or_else(|e| panic!("{op}: {e}"));
        if r["ok"] == true {
            return r["result"].clone();
        }
        if r["error"]["code"] != "Busy" || attempt == 5 {
            panic!("{op} failed: {r}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unreachable!()
}

/// One landing by `agent`: a fresh folder with `file` written, landed, released.
fn land_file(rpc: &Rpc, agent: &str, file: &str, bad: bool, task: &str) -> (Value, Vec<Value>) {
    let started = call(
        rpc,
        "start",
        json!({"project": PROJECT, "task": task, "agent": agent}),
    );
    let notices = started["reverted"].as_array().cloned().unwrap_or_default();
    let (folder, path) = (
        started["folder"].as_str().expect("folder").to_string(),
        started["path"].as_str().expect("path").to_string(),
    );
    write(
        Path::new(&path),
        file,
        if bad { "BREAK\n" } else { "fine\n" },
    );
    let landed = call(
        rpc,
        "land",
        json!({"folder": folder, "agent": agent, "motive": task}),
    );
    call(rpc, "release", json!({"folder": folder, "agent": agent}));
    (landed, notices)
}

/// Runs the scenario.
pub fn run(config: VerifySwarmConfig) -> VerifySwarmReport {
    let sandbox = Sandbox::new();
    let src = sandbox.src();
    let counter = sandbox.scratch().join("runs");
    let script = format!(
        "echo run >> \"{}\"\nsleep {:.3}\nfail=0\nfor f in src/*.txt; do\n  [ -f \"$f\" ] || continue\n  if grep -q BREAK \"$f\"; then echo \"test ${{f%.txt}}::broken ... FAILED\"; fail=1; fi\ndone\nexit $fail\n",
        counter.display(),
        config.test_ms as f64 / 1000.0
    );
    write(&src, "tests.sh", &script);
    write(&src, "src/seed.txt", "ok\n");
    write(
        &src,
        "jig.toml",
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\npoll_ms = 50\nmax_search_runs = 16\n[resources]\nport_base = 30000\n",
    );
    let user = sandbox.user_home();
    let daemon = Daemon::start(
        &sandbox.home(),
        &sandbox.work(),
        Some(&user),
        &sandbox.scratch().join("jigd.err"),
    );
    let rpc = daemon.rpc();
    call(
        &rpc,
        "import",
        json!({"project": PROJECT, "dir": src, "template": true}),
    );
    wait(&rpc, Duration::from_secs(120), |s| s["green"]["tx"] == 1);

    let landed: Arc<Mutex<Vec<(String, Landed)>>> = Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    let handles: Vec<_> = (0..config.agents)
        .map(|i| {
            let (rpc, landed) = (rpc.clone(), Arc::clone(&landed));
            std::thread::spawn(move || {
                let mut rng = Rng::new(config.seed ^ ((i as u64 + 1) * 0x9E37));
                let agent = format!("agent{i}");
                for k in 0..config.cycles {
                    std::thread::sleep(Duration::from_millis(rng.range(0, 300)));
                    let bad = rng.chance(config.break_percent);
                    let file = format!("src/a{i}-{k}.txt");
                    let (r, _) =
                        land_file(&rpc, &agent, &file, bad, &format!("cambio {k} de {agent}"));
                    landed.lock().unwrap().push((
                        agent.clone(),
                        Landed {
                            tx: r["tx"].as_u64().unwrap_or(0),
                            file,
                            bad,
                            fixed: false,
                        },
                    ));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("agent");
    }
    let landing_wall = started.elapsed();

    // Resolution: authors who are told (a reversion, or an incident that lists their change) fix it.
    let settle_start = Instant::now();
    let mut fixes = 0usize;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = call(&rpc, "verify_status", json!({"project": PROJECT}));
        let suspects: Vec<u64> = s["incident"]["suspects"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_u64).collect())
            .unwrap_or_default();
        let reverted: Vec<u64> = s["reverts"]
            .as_array()
            .map(|a| a.iter().filter_map(|r| r["tx"].as_u64()).collect())
            .unwrap_or_default();
        let mut work = Vec::new();
        for (agent, l) in landed.lock().unwrap().iter_mut() {
            if l.bad && !l.fixed && (suspects.contains(&l.tx) || reverted.contains(&l.tx)) {
                l.fixed = true;
                work.push((agent.clone(), l.file.clone()));
            }
        }
        for (agent, file) in work {
            let (r, _) = land_file(&rpc, &agent, &file, false, "arreglo tras el aviso");
            fixes += 1;
            landed.lock().unwrap().push((
                agent,
                Landed {
                    tx: r["tx"].as_u64().unwrap_or(0),
                    file: String::new(),
                    bad: false,
                    fixed: true,
                },
            ));
        }
        let quiet =
            s["running"].is_null() && s["incident"].is_null() && s["green"]["tx"] == s["tip"];
        if quiet
            && settle_start.elapsed() > Duration::from_millis(500)
            && s["tip"].as_u64()
                == call(&rpc, "verify_status", json!({"project": PROJECT}))["tip"].as_u64()
        {
            break;
        }
        if Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let settle_wall = settle_start.elapsed();

    let mut violations = Vec::new();
    let s = call(&rpc, "verify_status", json!({"project": PROJECT}));
    if !(s["incident"].is_null() && s["green"]["tx"] == s["tip"]) {
        violations.push(format!("el tronco no quedó verde y sin incidente: {s}"));
    }
    let records = call(&rpc, "log", json!({"project": PROJECT, "limit": 1000}))["records"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let by_tx = |tx: u64| {
        records
            .iter()
            .find(|r| r["tx"] == tx)
            .and_then(|r| r["time_unix_ms"].as_u64())
            .unwrap_or(0)
    };
    let reverts: Vec<&Value> = records
        .iter()
        .filter(|r| r["kind"]["type"] == "revert")
        .collect();
    let entered = records
        .iter()
        .filter(|r| r["kind"]["type"] == "land")
        .count();
    let all = landed.lock().unwrap().clone();
    let broken_entered = all.iter().filter(|(_, l)| l.bad).count();
    // The green tree holds no broken change.
    let dest = sandbox.scratch().join("green");
    call(
        &rpc,
        "export",
        json!({"project": PROJECT, "dest": dest, "green": true}),
    );
    let clean = std::fs::read_dir(dest.join("src"))
        .map(|d| {
            d.flatten().all(|e| {
                !std::fs::read_to_string(e.path())
                    .unwrap_or_default()
                    .contains("BREAK")
            })
        })
        .unwrap_or(false);
    if !clean {
        violations.push("el árbol verde contiene un cambio roto".into());
    }
    let events: Vec<Value> = std::fs::read_to_string(sandbox.home().join("activity.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let fails: Vec<(u64, u64)> = events
        .iter()
        .filter(|e| e["event"] == "verify" && e["phase"] == "fail")
        .filter_map(|e| Some((e["tip"].as_u64()?, e["time"].as_u64()?)))
        .collect();
    let detect_ms = all
        .iter()
        .filter(|(_, l)| l.bad)
        .filter_map(|(_, l)| {
            fails
                .iter()
                .filter(|(tip, _)| *tip >= l.tx)
                .map(|(_, t)| *t)
                .min()
                .map(|t| t.saturating_sub(by_tx(l.tx)))
        })
        .collect();
    let revert_ms = reverts
        .iter()
        .filter_map(|r| {
            Some(
                r["time_unix_ms"]
                    .as_u64()?
                    .saturating_sub(by_tx(r["kind"]["of"].as_u64()?)),
            )
        })
        .collect();
    let runs = std::fs::read_to_string(&counter).map_or(0, |t| t.lines().count());
    let _ = fixes;
    VerifySwarmReport {
        config,
        entered,
        broken_entered,
        reverted: reverts.len(),
        incidents: s["stats"]["incidents"].as_u64().unwrap_or(0),
        flaky: s["stats"]["flaky"].as_u64().unwrap_or(0),
        runs,
        baseline_runs: entered,
        landing_wall,
        settle_wall,
        baseline_serial: Duration::from_millis(config.test_ms * entered as u64),
        detect_ms,
        revert_ms,
        broken_total_ms: s["stats"]["ms_broken_total"].as_u64().unwrap_or(0),
        clean,
        violations,
    }
}

fn wait(rpc: &Rpc, limit: Duration, mut ok: impl FnMut(&Value) -> bool) {
    let started = Instant::now();
    loop {
        let s = call(rpc, "verify_status", json!({"project": PROJECT}));
        if ok(&s) {
            return;
        }
        assert!(started.elapsed() < limit, "timeout waiting for {s}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
