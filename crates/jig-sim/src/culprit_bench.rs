//! Finding the culprit among many unverified changes (contract F7 §12): `N` changes land while nothing
//! verifies, then one verification runs. A slow battery (simulated seconds scaled down with `sleep`)
//! and fast single tests; one, two or three culprits, an interaction of two changes, and a known
//! unstable test. Compares the previous method (bisect with the full battery) with F7's.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::daemon::Daemon;
use crate::rpc::Rpc;
use crate::synth::Sandbox;

const PROJECT: &str = "sim";
/// Simulated seconds of one full battery and of one narrow rerun (what the report prices them at).
pub const SIM_FULL_S: u64 = 60;
/// Simulated seconds of a rerun of the failed tests only.
pub const SIM_NARROW_S: u64 = 2;

/// What the scenario plants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plant {
    /// One change breaks one test.
    One,
    /// Two independent changes break two tests.
    Two,
    /// Three independent changes.
    Three,
    /// Two changes that pass alone and fail together.
    Interaction,
    /// One culprit, and a test known to be unstable that fails in the verifying round.
    FlakyAndOne,
}

/// Which method judges the failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    /// F4: the full battery for every probe; the output does not name files.
    OldBlind,
    /// F4: the full battery for every probe; the output names the file (F4's own hint works).
    OldHint,
    /// F7: analyzer, rerun of the failed tests only, line attribution.
    New,
}

/// One case.
#[derive(Debug, Clone, Copy)]
pub struct Case {
    /// Changes landed before the single verification.
    pub changes: usize,
    /// What is planted.
    pub plant: Plant,
    /// The method.
    pub method: Method,
    /// Real milliseconds a full battery sleeps (the simulated minute, scaled).
    pub full_ms: u64,
}

/// What a case measured.
#[derive(Debug, Clone)]
pub struct Report {
    /// The case.
    pub case: Case,
    /// Full battery runs.
    pub full_runs: usize,
    /// Narrow reruns.
    pub narrow_runs: usize,
    /// Real seconds from asking to verify until the verifier was quiet (landing excluded).
    pub wall: Duration,
    /// The same, with the runs priced at the simulated durations plus the measured non-battery time.
    pub simulated_s: f64,
    /// Load average when it ended.
    pub load: Option<f64>,
    /// Changes the server reverted.
    pub reverted: Vec<u64>,
    /// The changes that were planted as culprits.
    pub planted: Vec<u64>,
    /// The incident's reason, if one is open at the end.
    pub incident: Option<String>,
    /// Whether the outcome is the right one for the plant.
    pub correct: bool,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "| {} | {:?} | {:?} | {} | {} | {:.1} | {:.0} | {} | {} |",
            self.case.changes,
            self.case.plant,
            self.case.method,
            self.full_runs,
            self.narrow_runs,
            self.wall.as_secs_f64(),
            self.simulated_s,
            self.incident
                .clone()
                .unwrap_or_else(|| format!("{} revertidos", self.reverted.len())),
            if self.correct { "ok" } else { "MAL" },
        )
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, text).expect("write");
}

fn call(rpc: &Rpc, op: &str, args: Value) -> Value {
    for attempt in 0..8 {
        let id = format!("cb-{op}-{}", crate::rpc::unique());
        let r = rpc
            .call(&id, op, args.clone())
            .unwrap_or_else(|e| panic!("{op}: {e}"));
        if r["ok"] == true {
            return r["result"].clone();
        }
        if r["error"]["code"] != "Busy" || attempt == 7 {
            panic!("{op} failed: {r}");
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    unreachable!()
}

fn script(case: &Case, dir: &Path) -> String {
    let narrow_s = 0.02;
    let panic_line = match case.method {
        Method::OldBlind => ":",
        _ => "echo \"---- $n stdout ----\"; echo \"thread '$n' panicked at $f:1:1:\"",
    };
    let pair_line = match case.method {
        Method::OldBlind => ":",
        _ => {
            "echo \"---- pair::broken stdout ----\"; echo \"thread 'pair::broken' panicked at src/b.txt:1:1:\""
        }
    };
    format!(
        r#"echo "run $*" >> "{runs}"
names="$*"
if [ -z "$names" ]; then
  sleep {full}
  names="pair::broken flaky::once"
  for f in src/c*.txt; do [ -f "$f" ] && names="$names $(basename "$f" .txt)::broken"; done
else
  sleep {narrow}
fi
fail=0
for n in $names; do
  case "$n" in
    pair::broken)
      if grep -q X src/a.txt 2>/dev/null && grep -q Y src/b.txt 2>/dev/null; then
        echo "test pair::broken ... FAILED"; {pair_line}; fail=1; fi ;;
    flaky::once)
      if [ -f "{on}" ]; then echo "test flaky::once ... FAILED"; fail=1; [ "$(cat "{on}")" = once ] && rm -f "{on}"; fi ;;
    *::broken)
      f="src/${{n%%::*}}.txt"
      if [ -f "$f" ] && grep -q BREAK "$f"; then
        echo "test $n ... FAILED"; {panic_line}; fail=1; fi ;;
  esac
done
exit $fail
"#,
        runs = dir.join("runs").display(),
        full = case.full_ms as f64 / 1000.0,
        narrow = narrow_s,
        on = dir.join("flaky_on").display(),
    )
}

fn config(case: &Case) -> String {
    let extra = match case.method {
        Method::New => "failure_format = \"cargo\"\nrerun = \"sh tests.sh {tests_space}\"\n",
        _ => "",
    };
    format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 60\nflaky_threshold = 3\n{extra}[resources]\nport_base = 30000\n"
    )
}

fn land(rpc: &Rpc, agent: &str, file: &str, text: &str) -> u64 {
    let started = call(
        rpc,
        "start",
        json!({"project": PROJECT, "task": agent, "agent": agent}),
    );
    let (folder, path) = (
        started["folder"].as_str().expect("folder").to_string(),
        started["path"].as_str().expect("path").to_string(),
    );
    write(Path::new(&path), file, text);
    let landed = call(
        rpc,
        "land",
        json!({"folder": folder, "agent": agent, "motive": agent}),
    );
    call(rpc, "release", json!({"folder": folder, "agent": agent}));
    landed["tx"].as_u64().unwrap_or(0)
}

/// Lands the changes of `jobs` (`(file, text)`) from `threads` agents at once; returns each one's tx.
fn land_many(rpc: &Rpc, jobs: Vec<(String, String)>, threads: usize) -> Vec<u64> {
    let jobs = Arc::new(jobs);
    let next = Arc::new(AtomicUsize::new(0));
    let txs = Arc::new(Mutex::new(vec![0u64; jobs.len()]));
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let (rpc, jobs, next, txs) = (
                rpc.clone(),
                Arc::clone(&jobs),
                Arc::clone(&next),
                Arc::clone(&txs),
            );
            std::thread::spawn(move || {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    if i >= jobs.len() {
                        return;
                    }
                    let tx = land(&rpc, &format!("agent{t}-{i}"), &jobs[i].0, &jobs[i].1);
                    txs.lock().unwrap()[i] = tx;
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("lander");
    }
    #[allow(clippy::let_and_return)]
    let v = txs.lock().unwrap().clone();
    v
}

fn quiet_after_verify(rpc: &Rpc) {
    call(rpc, "verify_now", json!({"project": PROJECT}));
    let snapshot = |s: &Value| {
        json!([
            s["stats"]["runs"],
            s["tip"],
            s["green"]["tx"],
            s["reverts"],
            s["incident"]["id"]
        ])
    };
    let mut last = (Value::Null, Instant::now());
    let started = Instant::now();
    loop {
        let s = call(rpc, "verify_status", json!({"project": PROJECT}));
        let snap = snapshot(&s);
        if snap != last.0 || !s["running"].is_null() {
            last = (snap, Instant::now());
        } else if last.1.elapsed() > Duration::from_millis(1500) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1800),
            "never quiet: {s}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Runs one case.
pub fn run(case: Case) -> Report {
    let sandbox = Sandbox::new();
    let src = sandbox.src();
    let scratch = sandbox.scratch();
    write(&src, "tests.sh", &script(&case, &scratch));
    write(&src, "jig.toml", &config(&case));
    for f in ["src/seed.txt", "src/a.txt", "src/b.txt"] {
        write(&src, f, "ok\n");
    }
    let user = sandbox.user_home();
    let daemon = Daemon::start(
        &sandbox.home(),
        &sandbox.work(),
        Some(&user),
        &scratch.join("jigd.err"),
    );
    let rpc = daemon.rpc();
    call(
        &rpc,
        "import",
        json!({"project": PROJECT, "dir": src, "template": true}),
    );
    quiet_after_verify(&rpc);

    // The unstable test is made known first: it fails once and passes on the repeat.
    if case.plant == Plant::FlakyAndOne {
        history_round(&rpc, &scratch);
    }

    let n = case.changes;
    let (bad, pair): (Vec<usize>, Option<(usize, usize)>) = match case.plant {
        Plant::One | Plant::FlakyAndOne => (vec![n * 7 / 10], None),
        Plant::Two => (vec![n / 4, n * 4 / 5], None),
        Plant::Three => (vec![n / 5, n / 2, n * 9 / 10], None),
        Plant::Interaction => (vec![], Some((n / 5, n * 3 / 4))),
    };
    let jobs: Vec<(String, String)> = (0..n)
        .map(|i| match pair {
            Some((a, _)) if i == a => ("src/a.txt".to_string(), "X\n".to_string()),
            Some((_, b)) if i == b => ("src/b.txt".to_string(), "Y\n".to_string()),
            _ => (
                format!("src/c{i}.txt"),
                if bad.contains(&i) {
                    "BREAK\n"
                } else {
                    "fine\n"
                }
                .to_string(),
            ),
        })
        .collect();
    // Land in order, one at a time per slot of the plan, so the transaction numbers follow the plan.
    let txs = land_many(&rpc, jobs.clone(), 1);
    // (A single lander keeps `jobs[i]` at transaction `base + i`.)
    let planted: Vec<u64> = match pair {
        Some((a, b)) => vec![txs[a], txs[b]],
        None => bad.iter().map(|i| txs[*i]).collect(),
    };
    if case.plant == Plant::FlakyAndOne {
        std::fs::write(scratch.join("flaky_on"), "always").expect("flaky on");
    }
    let before = count_runs(&scratch);
    let started = Instant::now();
    quiet_after_verify(&rpc);
    // The reversion moves the tip: one more verification of the new tip (the same for every method).
    let s = call(&rpc, "verify_status", json!({"project": PROJECT}));
    if s["green"]["tx"] != s["tip"] && s["incident"].is_null() {
        quiet_after_verify(&rpc);
    }
    let wall = started.elapsed();
    let after = count_runs(&scratch);
    let s = call(&rpc, "verify_status", json!({"project": PROJECT}));
    let reverted: Vec<u64> = s["reverts"]
        .as_array()
        .map(|a| a.iter().filter_map(|r| r["tx"].as_u64()).collect())
        .unwrap_or_default();
    let incident = s["incident"]["reason"].as_str().map(str::to_string);
    let (full, narrow) = (after.0 - before.0, after.1 - before.1);
    let mut sorted_rev = reverted.clone();
    sorted_rev.sort_unstable();
    let mut sorted_pl = planted.clone();
    sorted_pl.sort_unstable();
    let correct = match case.plant {
        Plant::Interaction => reverted.is_empty() && incident.as_deref() == Some("interaction"),
        _ => sorted_rev == sorted_pl && incident.is_none(),
    };
    let overhead =
        wall.as_secs_f64() - (full as f64 * case.full_ms as f64 / 1000.0) - narrow as f64 * 0.02;
    Report {
        case,
        full_runs: full,
        narrow_runs: narrow,
        wall,
        simulated_s: full as f64 * SIM_FULL_S as f64
            + narrow as f64 * SIM_NARROW_S as f64
            + overhead.max(0.0),
        load: jig_fs::load_average(),
        reverted,
        planted,
        incident,
        correct,
    }
}

/// `(full runs, narrow runs)` the battery counted.
fn count_runs(dir: &Path) -> (usize, usize) {
    let text = std::fs::read_to_string(dir.join("runs")).unwrap_or_default();
    let full = text.lines().filter(|l| l.trim() == "run").count();
    (full, text.lines().count() - full)
}

/// One round in which the unstable test fails once and passes on the repeat (it enters the history).
fn history_round(rpc: &Rpc, scratch: &Path) {
    std::fs::write(scratch.join("flaky_on"), "once").expect("on");
    land(rpc, "history", "src/c_history.txt", "fine\n");
    quiet_after_verify(rpc);
    let _ = std::fs::remove_file(scratch.join("flaky_on"));
}
