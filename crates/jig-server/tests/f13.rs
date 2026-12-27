//! F13: two verification levels. `@verde` (any level) and `@verde-completo` (the full battery), `verify --now
//! --full`, `export --green` that needs the full one, and a failing full run searched over the whole stretch since
//! the last full green (docs/F13-CONTRATO.md). Real `jigd`, real files, fake commands: no model and no network.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(90);

/// The full battery `tests.sh` runs every `tests/*_test.sh` (as `<name>::checks`); the fast level (`affected`)
/// only ever picks `seed::checks`, which has no file: a break outside `seed` is invisible to it.
/// Every run is logged in `runs`.
fn project(scratch: &Path, extra: &str) -> tempfile::TempDir {
    let script = format!(
        r#"echo "run $*" >> "{runs}"
names="$*"
if [ -z "$names" ]; then
  for f in tests/*_test.sh; do
    [ -f "$f" ] && names="$names $(basename "$f" _test.sh)::checks"
  done
fi
fail=0
for n in $names; do
  base="${{n%%::*}}"
  f="tests/${{base}}_test.sh"
  [ -f "$f" ] || continue
  if ! sh "$f" >/dev/null 2>&1; then
    echo "test $n ... FAILED"; echo "---- $n stdout ----"
    echo "thread '$n' panicked at $f:1:1:"; fail=1
  fi
done
exit $fail
"#,
        runs = scratch.join("runs").display(),
    );
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {{tests_space}}\"\naffected = \"echo seed::checks\"\nrun_affected = \"sh tests.sh {{}}\"\nfull_every = 1000\n{extra}\n"
    );
    synthetic_project(&[
        ("jig.toml", &toml),
        ("tests.sh", &script),
        ("src/seed.txt", "ok\n"),
    ])
}

fn run_lines(scratch: &Path) -> Vec<String> {
    std::fs::read_to_string(scratch.join("runs"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn status(d: &Daemon) -> Value {
    d.ok("verify_status", json!({"project": "demo"}))
}

fn wait_status(d: &Daemon, what: &str, mut ok: impl FnMut(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    let reached = wait_until(LONG, || {
        last = status(d);
        ok(&last)
    });
    assert!(reached, "{what}: {last}");
    last
}

/// A first verification: with no green yet it is a full run, so both markers sit at `@1`.
fn baseline(d: &Daemon) {
    d.ok("verify_now", json!({"project": "demo"}));
    let s = wait_status(d, "baseline green", |s| s["green"]["tx"] == 1);
    assert_eq!(s["green_full"]["tx"], 1, "{s}");
}

fn land_files(d: &Daemon, agent: &str, files: &[(&str, &str)]) -> u64 {
    let (folder, path) = d.start("demo", &format!("tarea de {agent}"), agent);
    for (rel, text) in files {
        write(&path, rel, text);
    }
    d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": format!("cambio de {agent}")}),
    )["tx"]
        .as_u64()
        .unwrap()
}

/// A change the fast level cannot see: its test is `tests/<name>_test.sh`, not `seed`.
fn land_broken(d: &Daemon, agent: &str, name: &str) -> u64 {
    land_files(
        d,
        agent,
        &[
            (&format!("src/{name}.txt"), "BREAK\n"),
            (
                &format!("tests/{name}_test.sh"),
                &format!("# checks\nif grep -q BREAK src/{name}.txt; then exit 1; fi\n"),
            ),
        ],
    )
}

fn land_fine(d: &Daemon, agent: &str, name: &str) -> u64 {
    land_files(d, agent, &[(&format!("src/{name}.txt"), "fine\n")])
}

/// Asks for a fast round and waits for `@verde` to reach `tx`.
fn fast_green(d: &Daemon, tx: u64) -> Value {
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(d, "fast green", |s| s["green"]["tx"] == tx)
}

fn export_to(d: &Daemon, dir: &Path, extra: Value) -> Value {
    let mut args = json!({"project": "demo", "green": true, "dest": dir.join("out")});
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    d.ok("export", args)
}

#[test]
fn a_fast_green_moves_only_verde_and_the_full_one_moves_both() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let b = land_fine(&d, "a1", "b");
    let s = fast_green(&d, b);
    assert_eq!(s["green"]["scope"], "affected", "{s}");
    assert_eq!(
        s["green_full"]["tx"], 1,
        "the full marker did not move: {s}"
    );
    assert_eq!(s["unfull"], b - 1, "{s}");
    assert_eq!(s["unverified"], 0, "{s}");

    // `--full` runs the whole battery although the tip is already green at the fast level.
    let before = run_lines(scratch.path()).len();
    let queued = d.ok("verify_now", json!({"project": "demo", "full": true}));
    assert_eq!(queued["full"], true, "{queued}");
    let s = wait_status(&d, "full green", |s| s["green_full"]["tx"] == b);
    assert_eq!(s["green"]["tx"], b, "a full green also moves @verde: {s}");
    assert_eq!(s["green_full"]["scope"], "full", "{s}");
    assert_eq!(s["unfull"], 0, "{s}");
    let lines = run_lines(scratch.path());
    assert_eq!(lines.len(), before + 1, "{lines:?}");
    assert_eq!(
        lines.last().unwrap().trim(),
        "run",
        "the whole battery, not a selection"
    );

    // Asking again with nothing new runs nothing.
    let rounds = status(&d)["rounds"].as_u64().unwrap();
    d.ok("verify_now", json!({"project": "demo", "full": true}));
    wait_status(&d, "the idle round", |s| {
        s["rounds"].as_u64().unwrap() > rounds
    });
    assert_eq!(run_lines(scratch.path()).len(), before + 1);
}

#[test]
fn a_fast_receipt_never_stands_for_a_full_run() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let b = land_fine(&d, "a1", "b");
    fast_green(&d, b);
    let runs = run_lines(scratch.path());
    assert_eq!(runs.last().unwrap(), "run seed::checks", "{runs:?}");
    // The tree of @b has a green receipt, but of the fast command: the full request really runs.
    d.ok("verify_now", json!({"project": "demo", "full": true}));
    let s = wait_status(&d, "full green", |s| s["green_full"]["tx"] == b);
    assert_eq!(s["green_full"]["scope"], "full", "not by receipt: {s}");
    assert_eq!(s["stats"]["receipts_reused"], 0, "{s}");
    assert_eq!(run_lines(scratch.path()).len(), runs.len() + 1);
}

#[test]
fn export_green_needs_the_full_green_unless_told_otherwise() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let b = land_fine(&d, "a1", "b");
    let c = land_fine(&d, "a1", "c");
    fast_green(&d, c);
    // Default: the last full green (@1), and the answer says where the trunk is.
    let out = export_to(&d, scratch.path(), json!({}));
    assert_eq!(
        (out["tx"].as_u64(), out["level"].as_str()),
        (Some(1), Some("full")),
        "{out}"
    );
    assert_eq!(
        (out["tip"].as_u64(), out["green_tx"].as_u64()),
        (Some(c), Some(c)),
        "{out}"
    );
    assert_eq!(out["green_full_tx"], 1, "{out}");
    assert!(!scratch.path().join("out/src/b.txt").exists());
    std::fs::remove_dir_all(scratch.path().join("out")).unwrap();
    // Explicit fast level: the fast green.
    let out = export_to(&d, scratch.path(), json!({"level": "fast"}));
    assert_eq!(
        (out["tx"].as_u64(), out["level"].as_str()),
        (Some(c), Some("any")),
        "{out}"
    );
    assert!(scratch.path().join("out/src/c.txt").exists());
    std::fs::remove_dir_all(scratch.path().join("out")).unwrap();
    let e = d.err(
        "export",
        json!({"project": "demo", "green": true, "level": "slow", "dest": scratch.path().join("out")}),
    );
    assert!(
        e["message"].as_str().unwrap().contains("--green=full"),
        "{e}"
    );
    // `--verify` asks for the full level and waits for it: the tip itself is exported.
    let out = export_to(&d, scratch.path(), json!({"verify": true}));
    assert_eq!(
        (out["tx"].as_u64(), out["level"].as_str()),
        (Some(c), Some("full")),
        "{out}"
    );
    assert_eq!(status(&d)["green_full"]["tx"], c);
    let _ = b;
}

#[test]
fn green_affected_lets_the_fast_green_through_by_default() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import(
        "demo",
        project(scratch.path(), "green = \"affected\"").path(),
        true,
    );
    baseline(&d);
    let b = land_fine(&d, "a1", "b");
    fast_green(&d, b);
    let out = export_to(&d, scratch.path(), json!({}));
    assert_eq!(
        (out["tx"].as_u64(), out["level"].as_str()),
        (Some(b), Some("affected")),
        "{out}"
    );
    assert_eq!(status(&d)["green_rule"], "affected");
    std::fs::remove_dir_all(scratch.path().join("out")).unwrap();
    // The project's default can be overridden by asking for the full one.
    let out = export_to(&d, scratch.path(), json!({"level": "full"}));
    assert_eq!(out["tx"], 1, "{out}");
}

#[test]
fn a_full_run_that_fails_blames_and_reverts_the_change_the_fast_level_let_through() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    // A breaks a test the fast level never runs; B and C are fine. The three are green at the fast level.
    let a = land_broken(&d, "a1", "a");
    fast_green(&d, a);
    let b = land_fine(&d, "a2", "b");
    fast_green(&d, b);
    let c = land_fine(&d, "a3", "c");
    let s = fast_green(&d, c);
    assert_eq!(s["green_full"]["tx"], 1, "{s}");
    assert!(s["incident"].is_null(), "{s}");

    d.ok("verify_now", json!({"project": "demo", "full": true}));
    let s = wait_status(&d, "the reversion of A and the full green after it", |s| {
        s["green_full"]["tx"].as_u64().is_some_and(|g| g > c) && s["running"].is_null()
    });
    let reverts = s["reverts"].as_array().unwrap();
    assert_eq!(reverts.len(), 1, "only A is reverted: {s}");
    assert_eq!(reverts[0]["tx"], a, "{s}");
    assert_eq!(s["stats"]["reverts"], 1, "{s}");
    assert!(s["incident"].is_null(), "{s}");
    let tip = d.tip("demo");
    assert_eq!(
        s["green_full"]["tx"], tip,
        "the reversion is fully green: {s}"
    );
    assert_eq!(s["green"]["tx"], tip, "{s}");
    // B and C stay in the trunk, A's files are gone.
    let cat = |path: &str| d.call("cat", json!({"project": "demo", "path": path}));
    assert_eq!(cat("src/b.txt")["ok"], true);
    assert_eq!(cat("src/c.txt")["ok"], true);
    assert_eq!(cat("tests/a_test.sh")["ok"], false);
    // The culprit was found over A..C with the full battery, not with the selection.
    let lines = run_lines(scratch.path());
    assert!(
        lines.iter().filter(|l| l.trim() == "run").count() >= 2,
        "{lines:?}"
    );
}

#[test]
fn a_fast_green_does_not_close_an_incident_a_full_run_found() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    // Without auto-revert the full failure stays an incident.
    d.import(
        "demo",
        project(scratch.path(), "auto_revert = false").path(),
        true,
    );
    baseline(&d);
    let a = land_broken(&d, "a1", "a");
    fast_green(&d, a);
    d.ok("verify_now", json!({"project": "demo", "full": true}));
    let s = wait_status(&d, "the incident", |s| s["incident"].is_object());
    assert_eq!(s["green_full"]["tx"], 1, "{s}");
    // A later change is green at the fast level, and that does not settle a full failure.
    let b = land_fine(&d, "a2", "b");
    let s = fast_green(&d, b);
    assert!(s["incident"].is_object(), "still open: {s}");
    assert_eq!(s["green"]["tx"], b, "{s}");
}

// ---- the full battery when the queue is quiet (`full_when_idle`) ----

/// [`project`] as a server that verifies every change with a fast green, and runs the whole battery when
/// there is nothing else to do. The whole battery waits while `hold` exists and exits 127 while `unable` does.
fn idle_full_project(scratch: &Path) -> tempfile::TempDir {
    let dir = project(
        scratch,
        "green = \"affected\"\nfull_when_idle = true\nauto_revert = false\nincident_recheck_s = 1",
    );
    let toml = std::fs::read_to_string(dir.path().join("jig.toml")).unwrap();
    write(
        dir.path(),
        "jig.toml",
        &toml.replace("mode = \"manual\"", "mode = \"continuous\""),
    );
    let script = std::fs::read_to_string(dir.path().join("tests.sh")).unwrap();
    let wait = format!(
        "if [ -z \"$*\" ]; then\n  while [ -f \"{}\" ]; do sleep 0.05; done\n  [ -f \"{}\" ] && exit 127\nfi\nnames=",
        scratch.join("hold").display(),
        scratch.join("unable").display(),
    );
    write(dir.path(), "tests.sh", &script.replacen("names=", &wait, 1));
    dir
}

fn full_runs(scratch: &Path) -> usize {
    run_lines(scratch)
        .iter()
        .filter(|l| l.trim() == "run")
        .count()
}

/// The server has had time to do anything more it was going to do (past `incident_recheck_s` too).
fn settle(d: &Daemon) -> Value {
    std::thread::sleep(Duration::from_millis(2500));
    wait_status(d, "quiet", |s| s["running"].is_null())
}

fn idle_baseline(d: &Daemon) {
    wait_status(d, "baseline green", |s| {
        s["green_full"]["tx"] == 1 && s["running"].is_null()
    });
}

#[test]
fn a_quiet_queue_gets_one_full_run_after_the_fast_green() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", idle_full_project(scratch.path()).path(), true);
    idle_baseline(&d);
    assert_eq!(full_runs(scratch.path()), 1);
    let b = land_fine(&d, "a1", "b");
    let s = wait_status(&d, "the full green follows", |s| s["green_full"]["tx"] == b);
    assert_eq!(s["green"]["scope"], "full", "{s}");
    settle(&d);
    let lines = run_lines(scratch.path());
    assert_eq!(full_runs(scratch.path()), 2, "{lines:?}");
    assert!(
        lines.iter().any(|l| l == "run seed::checks"),
        "the fast level ran first: {lines:?}"
    );
}

#[test]
fn a_red_full_run_of_a_quiet_queue_is_not_repeated_on_the_same_tip() {
    let scratch = tempfile::tempdir().unwrap();
    let mut d = Daemon::launch();
    d.import("demo", idle_full_project(scratch.path()).path(), true);
    idle_baseline(&d);
    let b = land_broken(&d, "a1", "b");
    wait_status(&d, "the full run finds it", |s| {
        s["incident"].is_object() && s["running"].is_null()
    });
    let s = settle(&d);
    assert_eq!(s["green"]["tx"], b, "the fast green stands: {s}");
    assert_eq!(s["green_full"]["tx"], 1, "{s}");
    assert_eq!(
        full_runs(scratch.path()),
        2,
        "{:?}",
        run_lines(scratch.path())
    );
    // Not after a restart either.
    d.crash_and_restart();
    settle(&d);
    assert_eq!(
        full_runs(scratch.path()),
        2,
        "{:?}",
        run_lines(scratch.path())
    );
    // A new change is a new tip: it gets its own.
    let c = land_fine(&d, "a2", "c");
    wait_status(&d, "the next tip", |s| {
        s["green"]["tx"] == c && s["incident"]["tip"] == c && s["running"].is_null()
    });
    settle(&d);
    assert_eq!(
        full_runs(scratch.path()),
        3,
        "{:?}",
        run_lines(scratch.path())
    );
}

#[test]
fn an_inconclusive_full_run_of_a_quiet_queue_is_not_retried() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", idle_full_project(scratch.path()).path(), true);
    idle_baseline(&d);
    std::fs::write(scratch.path().join("unable"), "x").unwrap();
    let b = land_fine(&d, "a1", "b");
    wait_status(&d, "without a result", |s| s["inconclusive"]["tip"] == b);
    let s = settle(&d);
    assert!(s["incident"].is_null(), "{s}");
    assert_eq!(
        full_runs(scratch.path()),
        2,
        "{:?}",
        run_lines(scratch.path())
    );
}

#[test]
fn a_new_change_takes_over_from_the_full_run_of_a_quiet_queue() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", idle_full_project(scratch.path()).path(), true);
    idle_baseline(&d);
    let hold = scratch.path().join("hold");
    std::fs::write(&hold, "x").unwrap();
    land_fine(&d, "a1", "b");
    assert!(
        wait_until(LONG, || full_runs(scratch.path()) == 2),
        "{:?}",
        run_lines(scratch.path())
    );
    // The full run of @2 never ends by itself; @3 does not wait for it.
    let c = land_fine(&d, "a2", "c");
    let s = wait_status(&d, "fast green of the new tip", |s| s["green"]["tx"] == c);
    assert_eq!(s["green_full"]["tx"], 1, "{s}");
    assert!(
        s["incident"].is_null() && s["inconclusive"].is_null(),
        "{s}"
    );
    std::fs::remove_file(&hold).unwrap();
    wait_status(&d, "full green of the new tip", |s| {
        s["green_full"]["tx"] == c
    });
    settle(&d);
    assert_eq!(
        full_runs(scratch.path()),
        3,
        "{:?}",
        run_lines(scratch.path())
    );
}
