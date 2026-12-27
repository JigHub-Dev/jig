//! F7: finding the culprit fast without models (contract docs/F7-CONTRATO.md §3 to §9). Real `jigd`,
//! a battery that reports cargo-style failures, `rerun` that runs only what failed.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(90);

/// The battery `tests.sh`: with no arguments it runs every test, with names (`cN::broken`, `pair::broken`,
/// `flaky::once`) only those. Every run is counted in `runs` (`run` plus the arguments). A file
/// `src/cN.txt` with BREAK fails `cN::broken` (with a panic line naming the file); `src/a.txt` with X and
/// `src/b.txt` with Y fail `pair::broken` together; `flaky_on` makes `flaky::once` fail every time and
/// `arm` makes it fail once.
fn project(dir: &Path, verify: &str) -> tempfile::TempDir {
    let (arm, done, on) = (dir.join("arm"), dir.join("done"), dir.join("flaky_on"));
    let script = format!(
        r#"echo "run $*" >> "{runs}"
names="$*"
if [ -z "$names" ]; then
  names="pair::broken flaky::once"
  for f in src/c*.txt; do [ -f "$f" ] && names="$names $(basename "$f" .txt)::broken"; done
fi
fail=0
for n in $names; do
  case "$n" in
    pair::broken)
      if grep -q X src/a.txt 2>/dev/null && grep -q Y src/b.txt 2>/dev/null; then
        echo "test pair::broken ... FAILED"; echo "---- pair::broken stdout ----"
        echo "thread 'pair::broken' panicked at src/b.txt:1:1:"; fail=1; fi ;;
    flaky::once)
      if [ -f "{on}" ] || {{ [ -f "{arm}" ] && [ ! -f "{done}" ]; }}; then
        touch "{done}"; echo "test flaky::once ... FAILED"; fail=1; fi ;;
    *::broken)
      f="src/${{n%%::*}}.txt"
      if [ -f "$f" ] && grep -q BREAK "$f"; then
        echo "test $n ... FAILED"; echo "---- $n stdout ----"
        echo "thread '$n' panicked at $f:1:1:"; fail=1; fi ;;
  esac
done
exit $fail
"#,
        runs = dir.join("runs").display(),
        arm = arm.display(),
        done = done.display(),
        on = on.display(),
    );
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {{tests_space}}\"\n{verify}"
    );
    synthetic_project(&[
        ("jig.toml", &toml),
        ("tests.sh", &script),
        ("src/seed.txt", "ok\n"),
        ("src/a.txt", "a\n"),
        ("src/b.txt", "b\n"),
    ])
}

fn run_lines(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("runs"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// (full runs, narrow runs).
fn counts(dir: &Path) -> (usize, usize) {
    let lines = run_lines(dir);
    let full = lines.iter().filter(|l| l.trim() == "run").count();
    (full, lines.len() - full)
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

/// Asks for a verification and waits until the verifier has been quiet for a while.
fn verify_now(d: &Daemon) {
    d.ok("verify_now", json!({"project": "demo"}));
    let snapshot = |s: &Value| {
        json!([
            s["stats"]["runs"],
            s["tip"],
            s["green"]["tx"],
            s["reverts"],
            s["incident"]["id"],
            s["stats"]["suppressed"]
        ])
    };
    let mut last = (Value::Null, std::time::Instant::now());
    let started = std::time::Instant::now();
    loop {
        let s = status(d);
        let snap = snapshot(&s);
        if snap != last.0 || !s["running"].is_null() {
            last = (snap, std::time::Instant::now());
        } else if last.1.elapsed() > Duration::from_millis(1500) {
            return;
        }
        assert!(started.elapsed() < LONG, "never quiet: {s}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn land_one(d: &Daemon, agent: &str, rel: &str, text: &str) -> u64 {
    let (folder, path): (String, PathBuf) = d.start("demo", &format!("tarea de {agent}"), agent);
    write(&path, rel, text);
    let r = d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": format!("cambio de {agent}")}),
    );
    d.ok("release", json!({"folder": folder, "agent": agent}));
    r["tx"].as_u64().unwrap()
}

fn baseline(d: &Daemon) {
    verify_now(d);
    wait_status(d, "the import is green", |s| s["green"]["tx"] == 1);
}

#[cfg(unix)]
/// A battery that is plain `pytest`, with neither `failure_format` nor `rerun`: a `python` of the
/// project's stands for it. It fails `t.py::test_c` while `src/c.txt` holds BREAK.
#[test]
fn without_any_setting_a_pytest_battery_reruns_only_what_failed_and_says_what_each_run_was_for() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        r#"echo "run $*" >> "{runs}"
shift 2
if [ -f src/c.txt ] && grep -q BREAK src/c.txt; then
  echo "=========================== short test summary info ============================"
  echo "FAILED t.py::test_c - assert 0"
  exit 1
fi
exit 0
"#,
        runs = dir.path().join("runs").display(),
    );
    let toml = "[commands]\ntest = \"PATH=bin:/usr/bin:/bin python -m pytest -q tests\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\n";
    let fake = format!("#!/bin/sh\n{script}");
    let source = synthetic_project(&[
        ("jig.toml", toml),
        ("bin/python", &fake),
        ("src/seed.txt", "ok\n"),
    ]);
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(source.path().join("bin/python"), mode).unwrap();
    let d = Daemon::launch();
    d.ok(
        "import",
        json!({"project": "demo", "dir": source.path().to_str().unwrap()}),
    );
    baseline(&d);
    for i in 0..2 {
        land_one(&d, &format!("a{i}"), &format!("src/n{i}.txt"), "ok\n");
    }
    let bad = land_one(&d, "bad", "src/c.txt", "BREAK\n");
    for i in 2..4 {
        land_one(&d, &format!("a{i}"), &format!("src/n{i}.txt"), "ok\n");
    }
    verify_now(&d);
    let s = wait_status(&d, "the culprit reverted", |s| {
        s["reverts"].as_array().is_some_and(|r| !r.is_empty()) && s["breakdown"].is_object()
    });
    assert_eq!(s["reverts"][0]["tx"], bad);
    let runs = s["breakdown"]["runs"].as_array().unwrap();
    assert_eq!(runs[0]["why"], "batería");
    assert_eq!(runs[1]["why"], "repetición");
    assert_eq!(runs[1]["scope"], "narrow");
    assert!(runs.iter().any(|r| r["why"] == "sin el culpable"));
    assert!(
        run_lines(dir.path())
            .iter()
            .any(|l| l.ends_with("t.py::test_c"))
    );
}

#[test]
fn a_culprit_among_thirty_changes_is_found_with_one_full_run_and_a_few_narrow_ones() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let mut culprit = 0;
    for i in 0..30 {
        let tx = if i == 21 {
            culprit = land_one(&d, &format!("a{i}"), &format!("src/c{i}.txt"), "BREAK\n");
            culprit
        } else {
            land_one(&d, &format!("a{i}"), &format!("src/c{i}.txt"), "fine\n")
        };
        assert!(tx > 1);
    }
    let before = counts(scratch.path());
    verify_now(&d);
    // The reversion moved the tip; the next verification (the full battery) turns it green.
    verify_now(&d);
    let s = wait_status(&d, "one reversion and a green tip", |s| {
        s["reverts"].as_array().is_some_and(|r| r.len() == 1) && s["green"]["tx"] == s["tip"]
    });
    assert_eq!(s["reverts"][0]["tx"], json!(culprit), "{s}");
    assert_eq!(s["incident"], Value::Null);
    let after = counts(scratch.path());
    // The first failing run and the verification of the reverted tip are the only full ones.
    assert_eq!(
        after.0 - before.0,
        2,
        "full runs: {:?}",
        run_lines(scratch.path())
    );
    assert!(
        after.1 - before.1 <= 5,
        "narrow runs: {:?}",
        run_lines(scratch.path())
    );
    assert!(s["stats"]["narrow_runs"].as_u64().unwrap() >= 3, "{s}");
}

#[test]
fn two_independent_culprits_are_each_reverted_with_their_own_proof() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let mut bad = Vec::new();
    for i in 0..12 {
        let broken = i == 3 || i == 9;
        let tx = land_one(
            &d,
            &format!("a{i}"),
            &format!("src/c{i}.txt"),
            if broken { "BREAK\n" } else { "fine\n" },
        );
        if broken {
            bad.push(tx);
        }
    }
    verify_now(&d);
    verify_now(&d);
    let s = wait_status(&d, "both reverted and green", |s| {
        s["reverts"].as_array().is_some_and(|r| r.len() == 2) && s["green"]["tx"] == s["tip"]
    });
    let mut reverted: Vec<u64> = s["reverts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["tx"].as_u64())
        .collect();
    reverted.sort_unstable();
    assert_eq!(reverted, bad, "{s}");
    assert_eq!(s["incident"], Value::Null, "{s}");
    // X2: these reversions had no incident, and each line says so.
    for r in s["reverts"].as_array().unwrap() {
        assert_eq!(r.get("incident_id"), Some(&Value::Null), "{r}");
    }
}

#[test]
fn two_changes_that_only_break_together_are_an_incident_naming_both_and_nothing_is_reverted() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let mut pair = Vec::new();
    for i in 0..10 {
        match i {
            2 => pair.push(land_one(&d, "ana", "src/a.txt", "X\n")),
            7 => pair.push(land_one(&d, "beto", "src/b.txt", "Y\n")),
            _ => {
                land_one(&d, &format!("a{i}"), &format!("src/c{i}.txt"), "fine\n");
            }
        }
    }
    verify_now(&d);
    let s = wait_status(&d, "an incident", |s| !s["incident"].is_null());
    assert_eq!(s["incident"]["reason"], "interaction", "{s}");
    let mut suspects: Vec<u64> = s["incident"]["suspects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .collect();
    suspects.sort_unstable();
    assert_eq!(suspects, pair, "{s}");
    assert_eq!(
        s["incident"]["responsible"]["tx"],
        json!(pair[1]),
        "the most recent of the two"
    );
    assert_eq!(s["reverts"], json!([]), "nothing is reverted blindly");
}

#[test]
fn a_known_unstable_test_does_not_start_a_search_until_it_fails_enough_rounds_in_a_row() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    // Round 1: it fails once and passes on the repeat: unstable, nobody is blamed.
    std::fs::write(scratch.path().join("arm"), "").unwrap();
    land_one(&d, "a1", "src/c1.txt", "fine\n");
    verify_now(&d);
    let s = wait_status(&d, "the flaky round is green", |s| {
        s["green"]["tx"] == s["tip"]
    });
    assert_eq!(s["stats"]["flaky"], 1, "{s}");
    assert_eq!(s["test_history"][0]["unstable"], true, "{s}");
    // From now on it fails every time (an environment problem): the next rounds are left alone.
    std::fs::write(scratch.path().join("flaky_on"), "").unwrap();
    for i in 2..4 {
        land_one(&d, &format!("a{i}"), &format!("src/c{i}.txt"), "fine\n");
        verify_now(&d);
        let s = status(&d);
        assert_eq!(s["incident"], Value::Null, "round {i}: {s}");
        assert_eq!(s["reverts"], json!([]));
        assert_eq!(s["stats"]["suppressed"], json!(i - 1), "{s}");
        assert_ne!(s["green"]["tx"], s["tip"], "never green while it fails");
    }
    // Third round in a row: now it is treated like any failure and searched for.
    land_one(&d, "a4", "src/c4.txt", "fine\n");
    verify_now(&d);
    let s = status(&d);
    assert!(
        !s["incident"].is_null() || s["reverts"].as_array().is_some_and(|r| !r.is_empty()),
        "{s}"
    );
}

/// The pilot's first real failure: the battery runs `go test` and then a web runner that logs far more than the
/// verifier keeps. The reversion must name the Go test that failed, not the last line of the web runner.
#[test]
fn a_go_failure_followed_by_a_noisy_web_runner_is_reverted_under_its_own_name() {
    let script = r#"echo "run" >> runs
fail=0
echo "== go test (2 selectors)"
if grep -q BREAK src/cap.txt 2>/dev/null; then
  echo "--- FAIL: TestTelemetry (4.44s)"
  echo "    --- FAIL: TestTelemetry/new-group-alert (0.02s)"
  echo "        telemetry_test.go:641: new group: 0 alerts, want 1"
  echo "FAIL"
  printf 'FAIL\tgithub.com/x/backend/internal/telemetry\t4.805s\n'
  fail=1
else
  printf 'ok  \tgithub.com/x/backend/internal/telemetry\t4.8s\n'
fi
echo "== vitest (web + packages)"
i=0
while [ $i -lt 400 ]; do
  echo "web test: An update to MemberBar $i inside a test was not wrapped in act(...)."
  i=$((i+1))
done
echo "web test:  Test Files  104 passed (104)"
echo "web test:       Tests  904 passed (904)"
echo "web test: "
echo "web test: Done"
exit $fail
"#;
    let toml = "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"go\"\n";
    let project = synthetic_project(&[
        ("jig.toml", toml),
        ("tests.sh", script),
        ("src/seed.txt", "ok\n"),
    ]);
    let d = Daemon::launch();
    d.import("demo", project.path(), true);
    baseline(&d);
    land_one(&d, "ok1", "src/other.txt", "fine\n");
    let culprit = land_one(&d, "bad", "src/cap.txt", "BREAK\n");
    land_one(&d, "ok2", "src/more.txt", "fine\n");
    verify_now(&d);
    verify_now(&d);
    let s = wait_status(&d, "one reversion and a green tip", |s| {
        s["reverts"].as_array().is_some_and(|r| r.len() == 1) && s["green"]["tx"] == s["tip"]
    });
    let revert = &s["reverts"][0];
    assert_eq!(revert["tx"], json!(culprit), "{s}");
    assert_eq!(
        revert["tests"],
        json!([
            "github.com/x/backend/internal/telemetry::TestTelemetry",
            "github.com/x/backend/internal/telemetry::TestTelemetry/new-group-alert"
        ]),
        "{revert}"
    );
    let summary = revert["summary"].as_str().unwrap();
    assert!(
        summary.starts_with("github.com/x/backend/internal/telemetry::TestTelemetry y 1 más"),
        "{summary}"
    );
    assert!(!summary.contains("Done"), "{summary}");
    let shown = d.ok("show", json!({"project": "demo", "tx": culprit}));
    let tail = shown["report"]["output_tail"].as_str().unwrap();
    assert!(tail.len() <= 4000, "{}", tail.len());
    assert!(tail.contains("new group: 0 alerts, want 1"), "{tail}");
    assert!(
        tail.contains("FAIL\tgithub.com/x/backend/internal/telemetry"),
        "{tail}"
    );
    assert!(tail.ends_with("web test: Done"), "{tail}");
}

/// A project whose battery is `script`, run whole or with the names of the tests to rerun.
fn scripted(script: &str) -> tempfile::TempDir {
    let toml = "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {tests_space}\"\n";
    synthetic_project(&[
        ("jig.toml", toml),
        ("tests.sh", script),
        ("src/a.txt", "a\n"),
    ])
}

/// Two loaded-machine failures in two different tests (each passes when run again) are not evidence
/// against the one change that entered.
#[test]
fn runs_that_fail_in_different_tests_blame_nobody() {
    let scratch = tempfile::tempdir().unwrap();
    let at = scratch.path().display().to_string();
    let script = format!(
        r#"[ -f "{at}/arm" ] && [ $# = 0 ] || exit 0
if [ ! -f "{at}/one" ]; then touch "{at}/one"; echo "test slow::one ... FAILED"; exit 1; fi
if [ ! -f "{at}/two" ]; then touch "{at}/two"; echo "test slow::two ... FAILED"; exit 1; fi
exit 0
"#
    );
    let d = Daemon::launch();
    d.import("demo", scripted(&script).path(), true);
    baseline(&d);
    let tx = land_one(&d, "a1", "src/a.txt", "b\n");
    std::fs::write(scratch.path().join("arm"), "").unwrap();
    verify_now(&d);
    let s = status(&d);
    assert_eq!(s["stats"]["reverts"], 0, "{s}");
    assert_eq!(s["stats"]["flaky"], 1, "{s}");
    assert_eq!(s["incident"], Value::Null, "{s}");
    assert_eq!(s["tip"], json!(tx), "{s}");
}

/// A formatter check names files: the last change that touched them is the culprit, even when an
/// earlier one is where a search over the changes would stop.
#[test]
fn a_format_failure_blames_the_last_change_that_touched_the_files() {
    let script = r#"grep -q BREAK src/a.txt || exit 0
echo "Diff in $PWD/src/a.txt:1:"
exit 1
"#;
    let d = Daemon::launch();
    d.import("demo", scripted(script).path(), true);
    baseline(&d);
    let first = land_one(&d, "a1", "src/a.txt", "BREAK\n");
    let last = land_one(&d, "a2", "src/a.txt", "BREAK\nmore\n");
    land_one(&d, "a3", "src/b.txt", "b\n");
    verify_now(&d);
    let s = status(&d);
    let reverts = s["reverts"].as_array().unwrap();
    assert!(reverts.iter().any(|r| r["tx"] == json!(last)), "{s}");
    assert!(first < last);
}

/// A change that breaks the build is reverted by the file the compiler names, even when a test would
/// also fail on the last green.
#[test]
fn a_build_error_reverts_the_change_that_touched_the_file_without_looking_at_the_green() {
    let scratch = tempfile::tempdir().unwrap();
    let at = scratch.path().display().to_string();
    let script = format!(
        r#"echo run >> "{at}/runs"
if grep -q BREAK src/a.txt; then
  echo "error[E0308]: mismatched types"
  echo "  --> src/a.txt:1:1"
  echo 'error: could not compile `demo` (lib) due to 1 previous error'
  exit 101
fi
[ -f "{at}/arm" ] && {{ echo "test slow::one ... FAILED"; exit 1; }}
exit 0
"#
    );
    let d = Daemon::launch();
    d.import("demo", scripted(&script).path(), true);
    baseline(&d);
    let broken = land_one(&d, "a1", "src/a.txt", "BREAK\n");
    land_one(&d, "a2", "src/b.txt", "b\n");
    std::fs::write(scratch.path().join("arm"), "").unwrap();
    verify_now(&d);
    let s = status(&d);
    let reverts = s["reverts"].as_array().unwrap();
    assert!(reverts.iter().any(|r| r["tx"] == json!(broken)), "{s}");
    assert_eq!(s["stats"]["reverts"], 1, "{s}");
}

/// A test that fails on the tip and on the last green alike says nothing about the change.
#[test]
fn a_test_that_also_fails_on_the_green_reverts_nobody() {
    let scratch = tempfile::tempdir().unwrap();
    let arm = scratch.path().join("arm");
    let script = format!(
        "[ -f \"{}\" ] || exit 0\necho \"test load::always ... FAILED\"; exit 1\n",
        arm.display()
    );
    let d = Daemon::launch();
    d.import("demo", scripted(&script).path(), true);
    baseline(&d);
    let tx = land_one(&d, "a1", "src/a.txt", "b\n");
    std::fs::write(&arm, "").unwrap();
    verify_now(&d);
    let s = status(&d);
    assert_eq!(s["stats"]["reverts"], 0, "{s}");
    assert_eq!(s["stats"]["flaky"], 1, "{s}");
    assert_eq!(s["incident"], Value::Null, "{s}");
    assert_eq!(s["tip"], json!(tx), "{s}");
}

/// A different test failing on the green does not clear the change: only the tip's own tests count.
#[test]
fn another_test_failing_on_the_green_does_not_stop_the_reversion() {
    let scratch = tempfile::tempdir().unwrap();
    let arm = scratch.path().join("arm");
    let script = format!(
        r#"if grep -q BREAK src/a.txt; then echo "test a::broken ... FAILED"; exit 1; fi
[ -f "{}" ] && {{ echo "test other::env ... FAILED"; exit 1; }}
exit 0
"#,
        arm.display()
    );
    let d = Daemon::launch();
    d.import("demo", scripted(&script).path(), true);
    baseline(&d);
    let broken = land_one(&d, "a1", "src/a.txt", "BREAK\n");
    std::fs::write(&arm, "").unwrap();
    verify_now(&d);
    let s = status(&d);
    let reverts = s["reverts"].as_array().unwrap();
    assert!(reverts.iter().any(|r| r["tx"] == json!(broken)), "{s}");
    assert_eq!(s["stats"]["reverts"], 1, "{s}");
    assert_eq!(s["flaky"][0]["tests"][0], "other::env", "{s}");
}

/// A change that only reschedules the verifier cannot break a test, whatever the battery does then.
#[test]
fn a_change_that_touches_nothing_the_battery_runs_is_never_the_culprit() {
    let scratch = tempfile::tempdir().unwrap();
    let arm = scratch.path().join("arm");
    let script = format!(
        "[ -f \"{}\" ] || exit 0\necho \"test load::always ... FAILED\"; exit 1\n",
        arm.display()
    );
    let p = scripted(&script);
    let d = Daemon::launch();
    d.import("demo", p.path(), true);
    baseline(&d);
    let toml = std::fs::read_to_string(p.path().join("jig.toml")).unwrap();
    let tx = land_one(
        &d,
        "a1",
        "jig.toml",
        &toml.replace("poll_ms = 50", "poll_ms = 60"),
    );
    std::fs::write(&arm, "").unwrap();
    verify_now(&d);
    let s = status(&d);
    assert_eq!(s["stats"]["reverts"], 0, "{s}");
    assert_eq!(s["stats"]["flaky"], 1, "{s}");
    assert_eq!(s["incident"], Value::Null, "{s}");
    assert_eq!(s["tip"], json!(tx), "{s}");
}
