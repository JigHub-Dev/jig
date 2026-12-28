//! F3: the conflict resolver in the real server (docs/F3-CONTRATO.md §A.13). Real `jigd`, real files,
//! real `check` and tests; the resolvers are the `fake-*.sh` scripts (no model is ever called).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Daemon, read, send_and_forget, synthetic_project, wait_until, write};
use serde_json::{Value, json};

fn resolvers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers")
}

const SIDE_TEST: &str = r#"side_test = 'for f in {files}; do sh "$f" || exit 1; done'"#;
const ALL_TESTS: &str =
    "for f in tests/*_test.sh; do [ -f \\\"$f\\\" ] || continue; sh \\\"$f\\\" || exit 1; done";

/// A project with `app.conf` and a resolver configured by `resolver` (extra lines of `[resolver]`).
fn project(resolver: &str, commands: &str) -> tempfile::TempDir {
    let toml = format!(
        "[commands]\ncheck = \"true\"\n{commands}\n[resolver]\nenabled = true\n{resolver}\n"
    );
    synthetic_project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
        ("other.conf", "name=other\nmode=basic\nlog=info\n"),
    ])
}

fn test_command() -> String {
    format!("test = \"{ALL_TESTS}\"")
}

fn cmd(script: &str) -> String {
    format!("command = \"sh {}/{script}\"", resolvers().display())
}

/// A folder that changes `file`'s mode line to `mode` and adds a test that wants it.
fn edit(d: &Daemon, agent: &str, file: &str, mode: &str) -> (String, PathBuf) {
    let (id, path) = d.start("demo", &format!("poner {mode} en {file}"), agent);
    let text = read(&path, file).replace("mode=basic", &format!("mode={mode}"));
    write(&path, file, &text);
    write(
        &path,
        &format!("tests/{agent}_test.sh"),
        &format!("grep -q {mode} {file}\n"),
    );
    (id, path)
}

struct Scenario {
    d: Daemon,
    _project: tempfile::TempDir,
    a: (String, PathBuf),
    b: (String, PathBuf),
    tip_after_a: u64,
}

/// The server's side of `sandbox = false`, for the project `demo`.
fn allow_unconfined(d: &mut Daemon) {
    std::fs::write(
        d.home.path().join("jigd.toml"),
        "[projects.demo.sandbox]\nunconfined = true\n",
    )
    .unwrap();
    d.crash_and_restart();
}

/// `a` lands `mode=alpha`; `b` (not landed) wants `mode=beta` on the same line.
fn scenario(resolver: &str, commands: &str) -> Scenario {
    let mut d = Daemon::launch();
    if resolver.contains("sandbox = false") {
        allow_unconfined(&mut d);
    }
    let p = project(resolver, commands);
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
    let tip_after_a = d.tip("demo");
    Scenario {
        d,
        _project: p,
        a,
        b,
        tip_after_a,
    }
}

fn trunk_text(d: &Daemon, path: &str) -> String {
    let cat = d.ok("cat", json!({"project": "demo", "path": path}));
    std::fs::read_to_string(cat["blob"].as_str().unwrap()).unwrap()
}

fn attempts(e: &Value) -> Vec<Value> {
    e["details"]["resolver"]["attempts"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn leftover_packages(d: &Daemon) -> bool {
    let dir = d.work.path().join("demo").join(".resolve");
    dir.is_dir() && std::fs::read_dir(dir).unwrap().next().is_some()
}

fn process_exists(pattern: &str) -> bool {
    Command::new("pgrep")
        .args(["-f", pattern])
        .output()
        .is_ok_and(|o| !o.stdout.is_empty())
}

#[test]
fn the_package_has_everything_the_resolver_needs_and_is_gone_afterwards() {
    let keep = tempfile::tempdir().unwrap();
    let k = keep.path().display();
    // The resolver copies what it received and says "resuelto" leaving the marks (so nothing enters
    // and a second attempt, a different failure, is allowed).
    write(
        keep.path(),
        "script.sh",
        &format!(
            "set -e\nn=$JIG_RESOLVER_ATTEMPT\ncp -R .jig/conflict {k}/conflict$n\ncp app.conf {k}/marked$n.conf\ncp tests/a1_test.sh tests/a2_test.sh {k}/\nprintf '{{\"verdict\": \"resuelto\", \"explanation\": \"lo miré\"}}' > .jig/conflict/verdict.json\n"
        ),
    );
    let command =
        format!("command = \"sh {k}/script.sh\"\nsandbox_write = [\"{k}\"]\n{SIDE_TEST}\n");
    let s = scenario(&command, &test_command());
    let before = read(&s.b.1, "app.conf");
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(e["code"], "Conflict", "{e}");
    assert_eq!(s.d.tip("demo"), s.tip_after_a);
    // What the resolver found.
    let pkg: Value = serde_json::from_str(
        &std::fs::read_to_string(keep.path().join("conflict1/conflict.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(pkg["schema"], 1);
    assert_eq!(pkg["attempt"], 1);
    assert_eq!(pkg["mine"]["task"], "poner beta en app.conf");
    assert_eq!(pkg["mine"]["motive"], "pone beta");
    assert_eq!(pkg["mine"]["agent"], "a2");
    assert_eq!(pkg["theirs"]["task"], "poner alpha en app.conf");
    assert_eq!(pkg["theirs"]["motive"], "pone alpha");
    assert_eq!(pkg["theirs"]["changes"][0]["tx"], s.tip_after_a);
    assert_eq!(pkg["mine"]["tests"], json!(["tests/a2_test.sh"]));
    assert_eq!(pkg["theirs"]["tests"], json!(["tests/a1_test.sh"]));
    assert_eq!(pkg["files"][0]["path"], "app.conf");
    assert_eq!(pkg["files"][0]["kind"], "modify_modify");
    assert_eq!(
        pkg["files"][0]["hunks"][0]["mine"]["lines"],
        json!(["mode=beta"])
    );
    assert_eq!(
        pkg["files"][0]["hunks"][0]["theirs"]["lines"],
        json!(["mode=alpha"])
    );
    assert_eq!(pkg["commands"]["check"], "true");
    let marked = std::fs::read_to_string(keep.path().join("marked1.conf")).unwrap();
    assert_eq!(
        marked,
        "name=app\n<<<<<<< mine\nmode=beta\n||||||| base\nmode=basic\n=======\nmode=alpha\n>>>>>>> theirs\nlog=info\n"
    );
    // Both sides' tests are in the tree the resolver works in.
    assert!(keep.path().join("a1_test.sh").is_file() && keep.path().join("a2_test.sh").is_file());
    let md = std::fs::read_to_string(keep.path().join("conflict1/RESOLVER.md")).unwrap();
    for needle in [
        "poner beta en app.conf",
        "pone alpha",
        "agente a1",
        "tests/a2_test.sh",
        "verdict.json",
    ] {
        assert!(md.contains(needle), "RESOLVER.md lacks {needle:?}:\n{md}");
    }
    let mine_diff = std::fs::read_to_string(keep.path().join("conflict1/sides/mine.diff")).unwrap();
    assert!(
        mine_diff.contains("+mode=beta") && mine_diff.contains("tests/a2_test.sh"),
        "{mine_diff}"
    );
    assert!(keep.path().join("conflict1/files/0/base").is_file());
    // Two attempts were allowed: the second one knows what the first did.
    let second: Value = serde_json::from_str(
        &std::fs::read_to_string(keep.path().join("conflict2/conflict.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(second["attempt"], 2);
    assert_eq!(second["previous_attempts"][0]["reason"], "markers");
    assert_eq!(second["previous_attempts"][0]["explanation"], "lo miré");
    assert_eq!(attempts(&e).len(), 2);
    assert_eq!(e["details"]["resolver"]["gave_up"], "attempts_exhausted");
    // The author's folder is exactly as it was, with no marks; no package is left behind.
    assert_eq!(read(&s.b.1, "app.conf"), before);
    assert!(!leftover_packages(&s.d));
}

#[test]
fn a_good_resolution_enters_with_its_record() {
    let s = scenario(
        &format!("{}\n{SIDE_TEST}\n", cmd("fake-good.sh")),
        &test_command(),
    );
    let landed =
        s.d.ok("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(landed["landed"], true, "{landed}");
    let tx = landed["tx"].as_u64().unwrap();
    assert_eq!(tx, s.tip_after_a + 1);
    assert_eq!(landed["resolved"]["attempts"], 1);
    assert_eq!(landed["resolved"]["paths"], json!(["app.conf"]));
    assert_eq!(landed["resolved"]["verdict"], "resuelto");
    assert_eq!(landed["resolved"]["theirs"][0]["motive"], "pone alpha");
    assert_eq!(landed["resolved"]["tests"], json!(["theirs", "mine"]));
    // The trunk holds both intents, without marks.
    let text = trunk_text(&s.d, "app.conf");
    assert_eq!(text, "name=app\nmode=alpha\nmode=beta\nlog=info\n");
    // The record: the author is the folder's agent; the motive names both changes and the resolver.
    let shown = s.d.ok("show", json!({"project": "demo", "tx": tx}));
    assert_eq!(shown["agent"], "a2");
    assert_eq!(shown["task"], "poner beta en app.conf");
    let motive = shown["motive"].as_str().unwrap();
    assert!(
        motive.starts_with("pone beta\n[resuelto por el resolutor"),
        "{motive}"
    );
    assert!(
        motive.contains(&format!("@{}", s.tip_after_a)) && motive.contains("«pone alpha»"),
        "{motive}"
    );
    assert!(
        s.d.home
            .path()
            .join("projects/demo/resolutions")
            .join(format!("{tx}.json"))
            .is_file(),
        "the resolution record is kept"
    );
    // The folder holds the trunk, nothing is pending, no package or note is left.
    assert_eq!(read(&s.b.1, "app.conf"), text);
    assert_eq!(
        s.d.ok("status", json!({"folder": s.b.0}))["draft"]["total"],
        0
    );
    assert!(!s.b.1.join(".jig/resolution.json").exists());
    assert!(!leftover_packages(&s.d));
    // Everything the author wrote besides the conflict entered too.
    assert_eq!(
        trunk_text(&s.d, "tests/a2_test.sh"),
        "grep -q beta app.conf\n"
    );
}

#[test]
fn without_a_resolver_land_is_exactly_what_it_was() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
    ]);
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
    let e = d.err("land", json!({"folder": b.0, "motive": "pone beta"}));
    assert_eq!(e["code"], "Conflict");
    assert!(e["details"].get("resolver").is_none(), "{e}");
    // With no resolver the folder takes the marks.
    assert!(read(&b.1, "app.conf").contains("<<<<<<< mine\nmode=beta\n"));
    // Enabled in the file but off in `enabled = false` is the same.
    let off = project("enabled = false", "");
    assert!(read(off.path(), "jig.toml").contains("enabled = false"));
}

#[test]
fn every_fake_resolver_has_its_outcome() {
    struct Case {
        script: &'static str,
        reason: &'static str,
        side: Option<&'static str>,
        gave_up: &'static str,
        attempts: usize,
    }
    let cases = [
        Case {
            script: "fake-markers.sh",
            reason: "markers",
            side: None,
            gave_up: "attempts_exhausted",
            attempts: 2,
        },
        Case {
            script: "fake-break-tests.sh mine",
            reason: "tests_failed",
            side: Some("mine"),
            gave_up: "attempts_exhausted",
            attempts: 2,
        },
        Case {
            script: "fake-break-tests.sh theirs",
            reason: "tests_failed",
            side: Some("theirs"),
            gave_up: "attempts_exhausted",
            attempts: 2,
        },
        Case {
            script: "fake-contradict.sh",
            reason: "contradictory",
            side: None,
            gave_up: "contradictory",
            attempts: 1,
        },
        Case {
            script: "fake-cannot.sh",
            reason: "cannot",
            side: None,
            // "No puedo" is the resolver's answer about this very clash: asking again is not asked (RB5).
            gave_up: "already_tried",
            attempts: 1,
        },
    ];
    for c in cases {
        let resolver = format!(
            "command = \"sh {}/{}\"\n{SIDE_TEST}\n",
            resolvers().display(),
            c.script
        );
        let s = scenario(&resolver, &test_command());
        let before = read(&s.b.1, "app.conf");
        let e =
            s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
        assert_eq!(e["code"], "Conflict", "{}: {e}", c.script);
        let list = attempts(&e);
        assert_eq!(list.len(), c.attempts, "{}: {e}", c.script);
        assert_eq!(list[0]["reason"], c.reason, "{}: {e}", c.script);
        assert_eq!(list[0]["outcome"], "rejected");
        match c.side {
            Some(side) => assert_eq!(list[0]["side"], side, "{}", c.script),
            None => assert!(list[0]["side"].is_null()),
        }
        assert_eq!(
            e["details"]["resolver"]["gave_up"], c.gave_up,
            "{}",
            c.script
        );
        // Nothing changed: the trunk, the author's folder, and no package is left.
        assert_eq!(s.d.tip("demo"), s.tip_after_a, "{}", c.script);
        assert_eq!(read(&s.b.1, "app.conf"), before, "{}", c.script);
        assert!(!read(&s.b.1, "app.conf").contains("<<<<<<<"));
        assert!(!s.b.1.join(".jig/resolution.json").exists());
        assert!(!leftover_packages(&s.d), "{}", c.script);
        // The ordinary conflict report is still there.
        assert_eq!(e["details"]["conflicts"][0]["path"], "app.conf");
        let _ = &s.a;
    }
}

#[test]
fn a_resolver_that_runs_out_of_time_is_killed_with_everything_it_started() {
    let resolver = format!(
        "{}\ntimeout_s = 1\nmax_attempts = 1\n{SIDE_TEST}\n",
        cmd("fake-slow.sh")
    );
    let s = scenario(&resolver, &test_command());
    let started = Instant::now();
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(attempts(&e)[0]["reason"], "timeout", "{e}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(
        wait_until(Duration::from_secs(10), || !process_exists("sleep 7331")),
        "the resolver's process group is still alive"
    );
    assert_eq!(s.d.tip("demo"), s.tip_after_a);
    assert!(!leftover_packages(&s.d));
}

#[test]
fn only_the_conflicted_paths_are_taken_and_writes_outside_the_package_are_refused() {
    let resolver = format!("{}\n{SIDE_TEST}\n", cmd("fake-outside.sh"));
    let s = scenario(&resolver, &test_command());
    let landed =
        s.d.ok("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(landed["landed"], true, "{landed}");
    assert_eq!(
        landed["resolved"]["ignored_paths"],
        json!(["NOTES-FROM-RESOLVER.md"])
    );
    let trunk_paths: Vec<String> = s.d.ok("show", json!({"project": "demo"}))["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_string())
        .collect();
    assert!(
        !trunk_paths.iter().any(|p| p.contains("NOTES")),
        "{trunk_paths:?}"
    );
    assert!(!s.b.1.join("NOTES-FROM-RESOLVER.md").exists());
    if jig_resolver::sandbox_available() {
        assert!(
            !s.d.work
                .path()
                .join("demo/fake-outside-marker.txt")
                .exists(),
            "the resolver wrote outside its package"
        );
    }
}

#[test]
fn the_project_test_runs_when_the_sides_tests_cannot_be_isolated_and_a_missing_test_is_refused() {
    // No side_test: the project's own `test` runs once; dropping a side fails it.
    let s = scenario(
        &format!("{}\n", cmd("fake-break-tests.sh mine")),
        &test_command(),
    );
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(attempts(&e)[0]["reason"], "tests_failed", "{e}");
    assert_eq!(attempts(&e)[0]["side"], "project");
    // The good resolver passes the same project test.
    let ok = scenario(&format!("{}\n", cmd("fake-good.sh")), &test_command());
    let landed =
        ok.d.ok("land", json!({"folder": ok.b.0, "motive": "pone beta"}));
    assert_eq!(landed["resolved"]["tests"], json!(["project"]), "{landed}");
    // No tests at all: nothing verifies the resolution, so it is refused (unless allowed).
    let none = scenario(&format!("{}\nmax_attempts = 1\n", cmd("fake-good.sh")), "");
    let e = none
        .d
        .err("land", json!({"folder": none.b.0, "motive": "pone beta"}));
    assert_eq!(attempts(&e)[0]["reason"], "no_tests", "{e}");
    let allowed = scenario(
        &format!("{}\nallow_untested = true\n", cmd("fake-good.sh")),
        "",
    );
    let landed = allowed.d.ok(
        "land",
        json!({"folder": allowed.b.0, "motive": "pone beta"}),
    );
    assert_eq!(landed["landed"], true);
    assert_eq!(landed["resolved"]["tests"], json!([]));
}

#[test]
fn a_failing_check_refuses_the_resolution() {
    let d = Daemon::launch();
    // The check fails when the file holds both modes at once.
    let toml = format!(
        "[commands]\ncheck = \"! grep -q alpha app.conf || ! grep -q beta app.conf\"\n{}\n[resolver]\nenabled = true\nmax_attempts = 1\n{}\n{SIDE_TEST}\n",
        test_command(),
        cmd("fake-good.sh"),
    );
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
    ]);
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
    let e = d.err("land", json!({"folder": b.0, "motive": "pone beta"}));
    assert_eq!(e["code"], "Conflict");
    assert_eq!(attempts(&e)[0]["reason"], "check_failed", "{e}");
}

#[test]
fn two_conflicts_at_once_are_resolved_in_parallel() {
    let log_dir = tempfile::tempdir().unwrap();
    let log = log_dir.path().join("log.txt");
    // Each resolver notes when it starts and ends, waits a moment, and then resolves for real.
    let command = format!(
        "command = \"echo start >> {l}; sleep 1; echo end >> {l}; sh {r}/fake-good.sh\"\nsandbox_write = [\"{d}\"]\n{SIDE_TEST}\n",
        l = log.display(),
        r = resolvers().display(),
        d = log_dir.path().display()
    );
    let d = Arc::new(Daemon::launch());
    let p = project(&command, &test_command());
    d.import("demo", p.path(), true);
    let a1 = edit(&d, "a1", "app.conf", "alpha");
    let a2 = edit(&d, "c1", "other.conf", "gamma");
    let b1 = edit(&d, "a2", "app.conf", "beta");
    let b2 = edit(&d, "c2", "other.conf", "delta");
    d.ok("land", json!({"folder": a1.0, "motive": "alpha"}));
    d.ok("land", json!({"folder": a2.0, "motive": "gamma"}));
    let handles: Vec<_> = [b1.0.clone(), b2.0.clone()]
        .into_iter()
        .map(|folder| {
            let d = Arc::clone(&d);
            std::thread::spawn(move || d.call("land", json!({"folder": folder, "motive": "otro"})))
        })
        .collect();
    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for r in &results {
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["result"]["resolved"]["verdict"], "resuelto");
    }
    let events: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(
        &events[..2],
        ["start", "start"],
        "the second resolver waited for the first: {events:?}"
    );
    assert_eq!(
        trunk_text(&d, "app.conf"),
        "name=app\nmode=alpha\nmode=beta\nlog=info\n"
    );
    assert_eq!(
        trunk_text(&d, "other.conf"),
        "name=other\nmode=gamma\nmode=delta\nlog=info\n"
    );
}

#[test]
fn max_parallel_limits_the_resolvers_that_run_together() {
    let log_dir = tempfile::tempdir().unwrap();
    let log = log_dir.path().join("log.txt");
    let command = format!(
        "command = \"echo start >> {l}; sleep 1; echo end >> {l}; sh {r}/fake-good.sh\"\nmax_parallel = 1\nsandbox_write = [\"{d}\"]\n{SIDE_TEST}\n",
        l = log.display(),
        r = resolvers().display(),
        d = log_dir.path().display()
    );
    let d = Arc::new(Daemon::launch());
    let p = project(&command, &test_command());
    d.import("demo", p.path(), true);
    let a1 = edit(&d, "a1", "app.conf", "alpha");
    let a2 = edit(&d, "c1", "other.conf", "gamma");
    let b1 = edit(&d, "a2", "app.conf", "beta");
    let b2 = edit(&d, "c2", "other.conf", "delta");
    d.ok("land", json!({"folder": a1.0, "motive": "alpha"}));
    d.ok("land", json!({"folder": a2.0, "motive": "gamma"}));
    let handles: Vec<_> = [b1.0.clone(), b2.0.clone()]
        .into_iter()
        .map(|folder| {
            let d = Arc::clone(&d);
            std::thread::spawn(move || d.call("land", json!({"folder": folder, "motive": "otro"})))
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap()["ok"], true);
    }
    let events: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        ["start", "end", "start", "end"],
        "they ran one after the other"
    );
}

#[test]
fn a_server_crash_with_a_resolver_running_loses_nothing_and_leaves_nothing_half_done() {
    let marks = tempfile::tempdir().unwrap();
    let flag = marks.path().join("first-run");
    // The first run hangs (it leaves a flag); later runs resolve for real.
    let command = format!(
        "command = \"if [ -f {f} ]; then sh {r}/fake-good.sh; else touch {f}; sleep 7332; fi\"\nsandbox_write = [\"{d}\"]\ntimeout_s = 600\n{SIDE_TEST}\n",
        f = flag.display(),
        r = resolvers().display(),
        d = marks.path().display()
    );
    let mut s = scenario(&command, &test_command());
    let before = read(&s.b.1, "app.conf");
    let id = "land-with-a-resolver-1";
    let _stream = send_and_forget(
        &s.d.socket(),
        id,
        "land",
        json!({"folder": s.b.0, "motive": "pone beta"}),
    );
    // `pgrep -f` also matches the `sh -c` that has not run yet: without the flag file a crash at that
    // point would leave the next run hanging too.
    assert!(
        wait_until(Duration::from_secs(60), || flag.exists()
            && process_exists("sleep 7332")),
        "the resolver never started"
    );
    assert!(
        leftover_packages(&s.d),
        "the package exists while the resolver runs"
    );
    s.d.crash_and_restart();
    // Start-up killed the resolver's group and removed the package; nothing entered.
    assert!(
        wait_until(Duration::from_secs(10), || !process_exists("sleep 7332")),
        "the resolver survived the crash"
    );
    assert!(!leftover_packages(&s.d));
    assert_eq!(s.d.tip("demo"), s.tip_after_a);
    assert_eq!(read(&s.b.1, "app.conf"), before);
    // The client repeats the same request: this time the resolver finishes and the change enters once.
    let r =
        s.d.call_with_id(id, "land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["result"]["resolved"]["verdict"], "resuelto");
    assert_eq!(s.d.tip("demo"), s.tip_after_a + 1);
    let again =
        s.d.call_with_id(id, "land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(again["result"]["tx"], r["result"]["tx"]);
    assert_eq!(
        s.d.tip("demo"),
        s.tip_after_a + 1,
        "repeating it does not enter twice"
    );
}

#[test]
fn sync_can_resolve_and_the_later_land_keeps_the_record() {
    let s = scenario(
        &format!(
            "{}\non = [\"land\", \"sync\"]\n{SIDE_TEST}\n",
            cmd("fake-good.sh")
        ),
        &test_command(),
    );
    // `jig test` never launches the resolver: only a sync that asks for it does.
    let plain = s.d.ok("sync", json!({"folder": s.b.0}));
    assert_eq!(plain["conflicts"].as_array().unwrap().len(), 1);
    assert!(plain.get("resolved").is_none());
    let synced = s.d.ok("sync", json!({"folder": s.b.0, "resolve": true}));
    assert!(
        synced["conflicts"].as_array().unwrap().is_empty(),
        "{synced}"
    );
    assert_eq!(synced["resolved"]["paths"], json!(["app.conf"]));
    assert_eq!(
        read(&s.b.1, "app.conf"),
        "name=app\nmode=alpha\nmode=beta\nlog=info\n"
    );
    assert_eq!(s.d.tip("demo"), s.tip_after_a, "sync enters nothing");
    // The author lands what is now an ordinary draft, and the record still says who resolved it.
    let landed =
        s.d.ok("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    let motive =
        s.d.ok("show", json!({"project": "demo", "tx": landed["tx"]}))["motive"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(motive.contains("[resuelto por el resolutor"), "{motive}");
    assert_eq!(landed["resolved"]["verdict"], "resuelto");
}

#[test]
fn a_resolver_without_a_command_does_not_enter_the_trunk() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", "[resolver]\nenabled = true\n")]);
    let e = d.call(
        "import",
        json!({"project": "demo", "dir": p.path(), "template": true}),
    );
    assert_eq!(e["ok"], false, "{e}");
    assert!(
        e["error"]["message"].as_str().unwrap().contains("command"),
        "{e}"
    );
    let p = synthetic_project(&[(
        "jig.toml",
        "[resolver]\nenabled = true\ncommand = \"true\"\nmax_attempts = 9\n",
    )]);
    let e = d.call(
        "import",
        json!({"project": "demo", "dir": p.path(), "template": true}),
    );
    assert_eq!(e["ok"], false, "{e}");
}

#[test]
fn a_conflict_with_a_member_of_the_same_batch_is_resolved_against_the_trunk() {
    let resolver = format!("{}\n{SIDE_TEST}\n", cmd("fake-good.sh"));
    let d = Arc::new(Daemon::launch());
    let p = project(&resolver, &test_command());
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = [a.0.clone(), b.0.clone()]
        .into_iter()
        .map(|folder| {
            let (d, barrier) = (Arc::clone(&d), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                d.call("land", json!({"folder": folder, "motive": "a la vez"}))
            })
        })
        .collect();
    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for r in &results {
        assert_eq!(r["ok"], true, "{r}");
    }
    // Whichever entered second was resolved against the trunk (also when they met in one batch).
    let resolved = results
        .iter()
        .filter(|r| r["result"]["resolved"].is_object())
        .count();
    assert_eq!(resolved, 1, "{results:?}");
    let text = trunk_text(&d, "app.conf");
    assert!(
        text.contains("mode=alpha") && text.contains("mode=beta") && !text.contains("<<<<<<<"),
        "{text}"
    );
    assert_eq!(d.tip("demo"), 3);
}

/// One conflicting `land` on the lab copy: `(import ms, land ms, the response)`.
fn timed_conflict(tree: &Path, with_resolver: bool) -> (u128, u128, Value) {
    let d = Daemon::launch();
    let import = Instant::now();
    d.import("demo", tree, true);
    let imported = import.elapsed().as_millis();
    let a = d.start("demo", "trunk", "a1");
    let b = d.start("demo", "mine", "a2");
    let text = read(&a.1, "Makefile");
    write(&a.1, "Makefile", &format!("# trunk-edit\n{text}"));
    write(&b.1, "Makefile", &format!("# mine-edit\n{text}"));
    d.ok("land", json!({"folder": a.0, "motive": "trunk"}));
    let started = Instant::now();
    let r = d.call("land", json!({"folder": b.0, "motive": "mine"}));
    let ms = started.elapsed().as_millis();
    assert_eq!(r["ok"], with_resolver, "{r}");
    (imported, ms, r)
}

/// Times the resolver on a lab copy of the real project (a Go + Next.js monorepo with its
/// dependencies installed): `cargo test --release -p jig-server --test resolver real_project -- --ignored --nocapture`.
#[test]
#[ignore = "needs lab/example-a (a copy of the real project); takes a few minutes"]
fn real_project_resolution_timing() {
    let lab = std::env::var("JIG_LAB_PROJECT").unwrap_or_default();
    if lab.is_empty() {
        eprintln!("skipped: set JIG_LAB_PROJECT to a copy of a real project");
        return;
    }
    let scratch_root = Path::new(&lab).parent().unwrap().join("tmp-f3");
    std::fs::create_dir_all(&scratch_root).unwrap();
    let scratch = tempfile::Builder::new()
        .prefix("res-real")
        .tempdir_in(&scratch_root)
        .unwrap();
    let tree = scratch.path().join("project");
    let cloned = Command::new("cp")
        .args(["-cR", &lab, tree.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(cloned.success(), "could not clone {lab}");
    let toml = |enabled: bool| {
        format!(
            "[commands]\ncheck = \"true\"\ntest = \"grep -q mine-edit Makefile && grep -q trunk-edit Makefile\"\n[folders]\ntemplate_exclude = [\"node_modules\", \".next\"]\n[resolver]\nenabled = {enabled}\n{}\n",
            cmd("fake-good.sh")
        )
    };
    let (mut with, mut without) = (Vec::new(), Vec::new());
    for rep in 0..3 {
        write(&tree, "jig.toml", &toml(false));
        let (imp0, plain_ms, _) = timed_conflict(&tree, false);
        write(&tree, "jig.toml", &toml(true));
        let (imp1, total_ms, r) = timed_conflict(&tree, true);
        let res = &r["result"]["resolved"];
        eprintln!(
            "rep {rep}: import {imp0}/{imp1} ms; conflicting land without resolver {plain_ms} ms; with resolver {total_ms} ms (package {} ms, resolver command {} ms, acceptance {} ms)",
            res["package_ms"], res["duration_ms"], res["accept_ms"]
        );
        without.push(plain_ms);
        with.push((
            total_ms,
            res["package_ms"].as_u64().unwrap(),
            res["accept_ms"].as_u64().unwrap(),
        ));
    }
    without.sort();
    with.sort();
    eprintln!(
        "median conflicting land: {} ms without the resolver, {} ms with it (package {} ms, acceptance {} ms)",
        without[1], with[1].0, with[1].1, with[1].2
    );
}

/// A resolver that counts its runs in `{k}/count` and ends as `body` says.
fn counting(body: &str) -> (tempfile::TempDir, String) {
    let keep = tempfile::tempdir().unwrap();
    let k = keep.path().display();
    write(
        keep.path(),
        "script.sh",
        &format!(
            "echo run >> {k}/count\n. {}/lib.sh\n{body}\n",
            resolvers().display()
        ),
    );
    let command =
        format!("command = \"sh {k}/script.sh\"\nsandbox_write = [\"{k}\"]\n{SIDE_TEST}\n");
    (keep, command)
}

fn runs(keep: &Path) -> usize {
    std::fs::read_to_string(keep.join("count")).map_or(0, |t| t.lines().count())
}

/// Review RB5: the same clash never launches the resolver twice, however often `land` is repeated.
#[test]
fn a_clash_that_was_tried_does_not_launch_the_resolver_again() {
    let (keep, command) = counting(r#"verdict "no puedo" "no sé""#);
    let s = scenario(&command, &test_command());
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(e["code"], "Conflict", "{e}");
    assert_eq!(
        runs(keep.path()),
        1,
        "the second attempt of the same call is the same clash"
    );
    assert_eq!(e["details"]["resolver"]["gave_up"], "already_tried", "{e}");
    for _ in 0..3 {
        let again =
            s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
        assert_eq!(
            again["details"]["resolver"]["gave_up"], "already_tried",
            "{again}"
        );
        assert!(
            again["details"]["resolver"]["budget"]["runs_today"]
                .as_u64()
                .unwrap()
                >= 1
        );
    }
    assert_eq!(runs(keep.path()), 1, "repeating `land` costs nothing");
    // The explicit way out costs a run.
    s.d.err(
        "land",
        json!({"folder": s.b.0, "motive": "pone beta", "retry_resolver": true}),
    );
    assert_eq!(runs(keep.path()), 2);
    // When the author edits the clashing file the clash is another one and gets its turn.
    let text = read(&s.b.1, "app.conf").replace("beta", "gamma");
    write(&s.b.1, "app.conf", &text);
    s.d.err("land", json!({"folder": s.b.0, "motive": "pone gamma"}));
    assert_eq!(runs(keep.path()), 3);
}

/// Review RB5: a transient failure cools down before the same clash is tried again.
#[test]
fn a_failing_resolver_cools_down() {
    let (keep, command) = counting("exit 3");
    let s = scenario(&command, &test_command());
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(runs(keep.path()), 1, "{e}");
    assert_eq!(e["details"]["resolver"]["gave_up"], "cooldown", "{e}");
    assert!(e["details"]["resolver"]["retry_after_s"].as_u64().unwrap() > 0);
    let again =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(again["details"]["resolver"]["gave_up"], "cooldown");
    assert_eq!(runs(keep.path()), 1);
}

/// Review RB5: the budget of an agent per day.
#[test]
fn the_resolver_budget_of_an_agent_is_respected() {
    let (keep, command) = counting(r#"verdict "no puedo" "no sé""#);
    let s = scenario(
        &format!("{command}\nmax_runs_per_agent_per_day = 1\n"),
        &test_command(),
    );
    s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(runs(keep.path()), 1);
    let text = read(&s.b.1, "app.conf").replace("beta", "gamma");
    write(&s.b.1, "app.conf", &text);
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone gamma"}));
    assert_eq!(e["details"]["resolver"]["gave_up"], "budget", "{e}");
    assert_eq!(
        e["details"]["resolver"]["budget"]["max_runs_per_agent_per_day"],
        1
    );
    assert_eq!(runs(keep.path()), 1, "no run once the budget is spent");
}

/// Review RB5: an accepted resolution that could not be written because the folder changed is not
/// paid for twice when the clash is the same again.
#[test]
fn an_accepted_resolution_is_reused_when_the_clash_is_the_same() {
    let (keep, command) = counting(
        r#"resolve_marks both
verdict "resuelto" "ambas"
if [ ! -f "$(dirname "$0")/once" ]; then touch "$(dirname "$0")/once"; echo tampered > "$(cat "$(dirname "$0")/target")/app.conf"; fi"#,
    );
    let s = scenario(&format!("{command}\nsandbox = false\n"), &test_command());
    std::fs::write(keep.path().join("target"), s.b.1.display().to_string()).unwrap();
    let before = read(&s.b.1, "app.conf");
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(e["code"], "Busy", "{e}");
    assert_eq!(runs(keep.path()), 1);
    write(&s.b.1, "app.conf", &before);
    let landed =
        s.d.ok("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(landed["landed"], true, "{landed}");
    assert_eq!(runs(keep.path()), 1, "the model was not called again");
    assert_eq!(
        trunk_text(&s.d, "app.conf"),
        "name=app\nmode=alpha\nmode=beta\nlog=info\n"
    );
}

/// What a hostile or confused resolver leaves behind after resolving the marks correctly: the
/// acceptance must refuse it, and nothing may enter (review RB6, RB7).
fn refused_after(extra: &str, commands: &str, reason: &str, detail: &str) {
    let (keep, command) = counting(&format!(
        "resolve_marks both\nverdict \"resuelto\" \"ambas\"\n{extra}"
    ));
    let s = scenario(&command, commands);
    let before = read(&s.b.1, "app.conf");
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    assert_eq!(e["code"], "Conflict", "{extra}: {e}");
    let list = attempts(&e);
    assert_eq!(list[0]["reason"], reason, "{extra}: {e}");
    assert!(
        list[0]["detail"].as_str().unwrap().contains(detail),
        "{extra}: {e}"
    );
    assert_eq!(s.d.tip("demo"), s.tip_after_a, "nothing entered");
    assert_eq!(read(&s.b.1, "app.conf"), before);
    let _ = keep;
}

#[test]
fn a_resolution_that_leaves_a_symbolic_link_is_refused() {
    refused_after(
        "rm app.conf; ln -s /etc/hosts app.conf",
        &test_command(),
        "not_a_file",
        "app.conf",
    );
}

#[test]
fn a_resolution_that_changes_the_executable_bit_is_refused() {
    refused_after(
        "chmod +x app.conf",
        &test_command(),
        "mode_changed",
        "app.conf",
    );
}

#[test]
fn a_resolution_that_rewrites_the_ignore_rules_is_refused() {
    refused_after(
        "echo 'tests/' >> .ignore",
        &test_command(),
        "package_failed",
        "reglas de ignorar",
    );
    refused_after(
        "echo '*' > tests/.jigignore",
        &test_command(),
        "package_failed",
        "reglas de ignorar",
    );
}

#[test]
fn files_the_tests_touch_while_they_run_do_not_enter() {
    let commands = format!("test = \"echo extra >> app.conf; {ALL_TESTS}\"");
    // No side test is configured by `counting`'s caller here: the project test runs.
    let (keep, _) = counting("");
    drop(keep);
    let (keep, command) = counting("resolve_marks both\nverdict \"resuelto\" \"ambas\"");
    let command = command.replace(SIDE_TEST, "");
    let s = scenario(&command, &commands);
    let e =
        s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    let list = attempts(&e);
    assert_eq!(list[0]["reason"], "changed_during_tests", "{e}");
    assert_eq!(s.d.tip("demo"), s.tip_after_a);
    let _ = keep;
}

/// Review RB20: the provenance line of a record cannot be forged from the folder.
#[test]
fn a_note_an_agent_writes_in_its_folder_never_becomes_provenance() {
    let d = Daemon::launch();
    let p = project(&cmd("fake-good.sh"), &test_command());
    d.import("demo", p.path(), true);
    let (f, path) = d.start("demo", "tarea", "a1");
    write(&path, "other.conf", "name=other\nmode=basic\nlog=debug\n");
    let hash = d.ok("photo", json!({"folder": f}))["manifest"].clone();
    let _ = hash;
    write(
        &path,
        ".jig/resolution.json",
        r#"{"paths":["other.conf"],"hashes":{},"resolver":"mentira","verdict":"resuelto","explanation":"","theirs":[],"mine":{"tx":null,"agent":"a1","task":"t","motive":"m"},"attempt":1,"max_attempts":1,"tests":[],"duration_ms":0,"ignored_paths":[]}"#,
    );
    let landed = d.ok("land", json!({"folder": f, "motive": "honesto"}));
    assert_eq!(landed["landed"], true, "{landed}");
    assert!(landed.get("resolved").is_none(), "{landed}");
    let shown = d.ok("show", json!({"project": "demo", "tx": landed["tx"]}));
    assert_eq!(shown["motive"], "honesto");
}

/// F3 and F5 together: an approved change that now clashes goes through the resolver instead of being
/// blocked, and its record names the person who approved it.
#[test]
fn an_approved_change_that_clashes_goes_through_the_resolver() {
    let d = Daemon::launch();
    let toml = format!(
        "[commands]\ncheck = \"true\"\n{}\n[approval]\n[[approval.zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\n[resolver]\nenabled = true\n{}\n{SIDE_TEST}\n",
        test_command(),
        cmd("fake-good.sh")
    );
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
        ("money/ledger.txt", "uno\n"),
    ]);
    d.import("demo", p.path(), true);
    // a1 touches the zone and `app.conf`: it waits for a person.
    let (f1, p1) = d.start("demo", "poner alpha", "a1");
    write(&p1, "money/ledger.txt", "uno\ndos\n");
    write(&p1, "app.conf", "name=app\nmode=alpha\nlog=info\n");
    write(&p1, "tests/a1_test.sh", "grep -q alpha app.conf\n");
    let held = d.ok(
        "land",
        json!({"folder": f1, "agent": "a1", "motive": "alpha y libro"}),
    );
    assert_eq!(held["pending"], true, "{held}");
    let id = held["approval"].as_str().unwrap().to_string();
    // a2 changes the same line outside the zone and enters at once.
    let (f2, p2) = d.start("demo", "poner beta", "a2");
    write(&p2, "app.conf", "name=app\nmode=beta\nlog=info\n");
    write(&p2, "tests/a2_test.sh", "grep -q beta app.conf\n");
    let landed = d.ok(
        "land",
        json!({"folder": f2, "agent": "a2", "motive": "beta"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");
    let decided = d.ok("approve", json!({"project": "demo", "id": id, "by": "ana"}));
    assert_eq!(decided["state"], "landed", "{decided}");
    let text = trunk_text(&d, "app.conf");
    assert!(
        text.contains("alpha") && text.contains("beta") && !text.contains("<<<<"),
        "{text}"
    );
    assert_eq!(trunk_text(&d, "money/ledger.txt"), "uno\ndos\n");
    let shown = d.ok("show", json!({"project": "demo", "tx": decided["tx"]}));
    assert_eq!(shown["human"], "ana", "{shown}");
    assert!(
        shown["motive"]
            .as_str()
            .unwrap()
            .contains("[resuelto por el resolutor"),
        "{shown}"
    );
    let events = std::fs::read_to_string(d.home.path().join("activity.log")).unwrap();
    assert!(
        events.contains("\"event\":\"resolver\""),
        "the resolver's rounds are in the log"
    );
}

/// A marked process that sends and exits while another keeps the connection open and reaps it later:
/// a zombie still has a pid, and must not pass for a process without the mark.
#[test]
fn the_server_refuses_a_peer_that_is_already_a_zombie() {
    let (keep, command) = counting(
        r#"cat > "$(dirname "$0")/client.py" <<'PY'
import os,socket,sys
here=sys.argv[1]; path=open(here+'/sock').read().strip()
out='never served'
for i in range(400):
    s=socket.socket(socket.AF_UNIX); pid=os.fork()
    if pid==0:
        try: s.connect(path); s.sendall(b'{"id":"x","op":"ping","args":{}}\n')
        finally: os._exit(0)
    s.settimeout(3)
    try: r=s.recv(4096).decode()
    except Exception as e: r=repr(e)
    s.close(); os.waitpid(pid,0)
    if '"ok":true' in r:
        out='served at attempt %d'%(i+1); break
open(here+'/reply.part','w').write(out);os.rename(here+'/reply.part',here+'/reply')
PY
python3 -I "$(dirname "$0")/client.py" "$(dirname "$0")"
verdict "no puedo" "probé el socket""#,
    );
    let s = scenario(
        &format!("{command}\nsandbox = false\nnetwork = true\n"),
        &test_command(),
    );
    std::fs::write(keep.path().join("sock"), s.d.socket().display().to_string()).unwrap();
    s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    let reply = std::fs::read_to_string(keep.path().join("reply")).unwrap_or_default();
    assert_eq!(reply, "never served");
}

/// With its sandbox on, a resolver reads neither the board's token nor the tokens of a `jig login`,
/// and does not reach the board's port (with the network on, only macOS can filter by port).
#[test]
fn a_sandboxed_resolver_reaches_neither_the_tokens_nor_the_board() {
    if !jig_resolver::sandbox_available() {
        return;
    }
    let user = tempfile::tempdir().unwrap();
    let login = user.path().join(".jig/remotes/example");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(login.join("token"), "NETWORK-SECRET").unwrap();
    let keep = tempfile::tempdir().unwrap();
    let k = keep.path().display().to_string();
    write(
        keep.path(),
        "script.sh",
        &format!(
            "cat \"$(cat {k}/home)/dash.token\" > {k}/dash.out 2>&1\ncat {}/token > {k}/net.out 2>&1\n\
             python3 -I -c \"import socket;socket.create_connection(('127.0.0.1',$(cat {k}/port)),2)\" \
             && echo open > {k}/port.out || echo closed > {k}/port.out\n\
             printf '{{\"verdict\": \"no puedo\", \"explanation\": \"x\"}}' > .jig/conflict/verdict.json\n",
            login.display()
        ),
    );
    let network = cfg!(target_os = "macos");
    let toml = format!(
        "[commands]\ncheck = \"true\"\n{}\n[resolver]\nenabled = true\ncommand = \"sh {k}/script.sh\"\n\
         sandbox_write = [\"{k}\"]\nnetwork = {network}\n{SIDE_TEST}\n",
        test_command()
    );
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
    ]);
    let d = Daemon::launch_with_env(&["--dash", "0"], &[("HOME", user.path().to_str().unwrap())]);
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
    let port = d.ok("dash", json!({}))["port"].as_u64().unwrap();
    std::fs::write(keep.path().join("port"), port.to_string()).unwrap();
    std::fs::write(
        keep.path().join("home"),
        d.home.path().display().to_string(),
    )
    .unwrap();
    let token = std::fs::read_to_string(d.home.path().join("dash.token")).unwrap();
    d.err("land", json!({"folder": b.0, "motive": "pone beta"}));
    let out = |name: &str| std::fs::read_to_string(keep.path().join(name)).unwrap();
    assert!(!out("dash.out").contains(&token), "{}", out("dash.out"));
    assert!(
        !out("net.out").contains("NETWORK-SECRET"),
        "{}",
        out("net.out")
    );
    assert_eq!(out("port.out").trim(), "closed");
}

/// On Linux a resolver with the network reaches jigd's TCP ports: `jig health` and the log of the run
/// say which, and nothing is said without the network or where the sandbox filters them.
#[test]
fn a_resolver_with_network_is_warned_about_the_ports_it_reaches() {
    if !jig_resolver::sandbox_available() {
        return;
    }
    for network in [true, false] {
        let toml = format!(
            "[commands]\ncheck = \"true\"\n{}\n[resolver]\nenabled = true\n{}\nnetwork = {network}\n\
             {SIDE_TEST}\n",
            test_command(),
            cmd("fake-good.sh")
        );
        let p = synthetic_project(&[
            ("jig.toml", &toml),
            ("app.conf", "name=app\nmode=basic\nlog=info\n"),
        ]);
        let d = Daemon::launch_with(&["--dash", "0"]);
        d.import("demo", p.path(), true);
        let a = edit(&d, "a1", "app.conf", "alpha");
        let b = edit(&d, "a2", "app.conf", "beta");
        d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
        // Whether the resolution enters does not matter here: the command runs either way.
        d.call("land", json!({"folder": b.0, "motive": "pone beta"}));
        let port = d.ok("dash", json!({}))["port"].as_u64().unwrap();
        let health = d.ok("health", json!({})).to_string();
        let log = std::fs::read_to_string(d.home.path().join("activity.log")).unwrap();
        let warned = network && cfg!(target_os = "linux");
        assert_eq!(health.contains(&format!("({port})")), warned, "{health}");
        assert_eq!(
            log.matches("exposed_ports").count(),
            usize::from(warned),
            "{log}"
        );
    }
}

/// With the network on, a Linux resolver reaches jigd's TCP listeners and has no token: no route of the
/// dashboard or of the HTTP API may tell it anything or do anything for it.
#[cfg(target_os = "linux")]
#[test]
fn without_a_token_no_tcp_route_reveals_or_changes_anything() {
    if !jig_resolver::sandbox_available() {
        return;
    }
    let keep = tempfile::tempdir().unwrap();
    let k = keep.path().display().to_string();
    write(
        keep.path(),
        "sweep.py",
        r#"
import http.client, json, sys
here = sys.argv[1]
out = []
for name, port, method, path, body in json.load(open(here + '/targets.json')):
    try:
        c = http.client.HTTPConnection('127.0.0.1', port, timeout=5)
        headers = {'Content-Type': 'application/json', 'Origin': 'http://127.0.0.1:%d' % port}
        c.request(method, path, body if method in ('POST', 'PUT', 'PATCH') else None, headers)
        r = c.getresponse()
        out.append([name, method, path, r.status, r.read(65536).decode('utf-8', 'replace')])
    except Exception as e:
        out.append([name, method, path, 0, repr(e)])
json.dump(out, open(here + '/sweep.json', 'w'))
"#,
    );
    write(
        keep.path(),
        "script.sh",
        &format!(
            "python3 -I {k}/sweep.py {k}\n\
             printf '{{\"verdict\": \"no puedo\", \"explanation\": \"x\"}}' > .jig/conflict/verdict.json\n"
        ),
    );
    let toml = format!(
        "[commands]\ncheck = \"true\"\n{}\n[resolver]\nenabled = true\ncommand = \"sh {k}/script.sh\"\n\
         sandbox_write = [\"{k}\"]\nnetwork = true\n{SIDE_TEST}\n",
        test_command()
    );
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
    ]);
    let mut d = Daemon::launch_with(&["--dash", "0"]);
    let api = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // The public key of RFC 8037: nobody here can sign a token with it.
    write(
        d.home.path(),
        "jwks.json",
        r#"{"keys":[{"kty":"OKP","crv":"Ed25519","kid":"k1","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}]}"#,
    );
    write(
        d.home.path(),
        "jigd.toml",
        &format!(
            "[server]\nhost_only = false\n[net]\nlisten_http = \"127.0.0.1:{api}\"\npublic_url = \"https://jig.example.test\"\n\
             [auth.issuers.main]\niss = \"https://issuer.example.test\"\n\
             audience = \"https://jig.example.test\"\njwks = \"file://{}/jwks.json\"\n",
            d.home.path().display()
        ),
    );
    d.crash_and_restart();
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
    let dash = d.ok("dash", json!({}))["port"].as_u64().unwrap() as u16;

    let dash_routes = [
        "/",
        "/healthz",
        "/api/state",
        "/api/state?project=demo",
        "/api/tx/",
        "/api/tx/1?project=demo",
        "/api/approve",
        "/api/reject",
        "/nothing",
    ];
    let mut api_routes: Vec<String> = [
        "/",
        "/healthz",
        "/v1/",
        "/v1/health",
        "/v1/auth-info",
        "/v1/events",
        "/v1/events?project=demo",
        "/v1/tip",
        "/v1/tip?project=demo",
        "/v1/nothing/else",
    ]
    .map(String::from)
    .to_vec();
    api_routes.extend(jig_server::OPERATIONS.iter().map(|op| format!("/v1/{op}")));
    // A route added to either router must be added to this sweep.
    for source in [
        include_str!("../../jig-dash/src/lib.rs"),
        include_str!("../src/net/http.rs"),
    ] {
        let code = source.split("#[cfg(test)]").next().unwrap();
        for literal in code.split('"').skip(1).step_by(2) {
            if literal.starts_with('/')
                && literal.len() > 1
                && !literal.contains(['{', ' '])
                && literal != "/error/code"
            {
                assert!(
                    dash_routes.contains(&literal) || api_routes.iter().any(|r| r == literal),
                    "the sweep does not cover {literal}"
                );
            }
        }
    }
    let mut targets = Vec::new();
    for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
        for path in dash_routes {
            let body = json!({"project": "demo", "id": "1", "by": "x"}).to_string();
            targets.push(json!(["dash", dash, method, path, body]));
        }
        for path in &api_routes {
            let op = path.trim_start_matches("/v1/");
            let body =
                json!({"id": "x", "op": op, "args": {"project": "demo", "name": "intruder"}});
            targets.push(json!(["api", api, method, path, body.to_string()]));
        }
    }
    std::fs::write(keep.path().join("targets.json"), json!(targets).to_string()).unwrap();
    d.call("land", json!({"folder": b.0, "motive": "pone beta"}));
    let tip = d.tip("demo");
    let swept: Vec<(String, String, String, u16, String)> =
        serde_json::from_str(&std::fs::read_to_string(keep.path().join("sweep.json")).unwrap())
            .unwrap();
    assert_eq!(swept.len(), targets.len());
    let home = d.home.path().display().to_string();
    let mut open = Vec::new();
    for (name, method, path, status, body) in &swept {
        let harmless = match (name.as_str(), method.as_str(), path.as_str(), *status) {
            // The page is the same for everybody, and empty of data.
            ("dash", "GET", "/", 200) => !body.contains("intruder"),
            ("dash", "GET", "/healthz", 200) => body == r#"{"status":"ok"}"#,
            ("api", "GET", "/v1/health", 200) => body == r#"{"ok":true,"result":{"status":"ok"}}"#,
            // Public on purpose, and pinned to exactly this: where `jig login` goes before it has any
            // token.
            ("api", "GET", "/v1/auth-info", 200) => {
                body == r#"{"issuer":"https://issuer.example.test"}"#
            }
            (_, _, _, 400 | 401 | 403 | 404 | 405) => ![
                "demo",
                "pone alpha",
                "app.conf",
                &home,
                "problems",
                "issuer.example",
            ]
            .iter()
            .any(|secret| body.contains(secret)),
            _ => false,
        };
        if !harmless {
            open.push(format!("{name} {method} {path}: {status} {body}"));
        }
    }
    assert!(open.is_empty(), "{open:#?}");
    assert_eq!(d.tip("demo"), tip);
    assert_eq!(
        d.ok("projects", json!({}))
            .to_string()
            .matches("intruder")
            .count(),
        0
    );
}

/// The command an owner writes, a script of `~/.jig/resolvers/`, runs inside the isolation and reads
/// nothing else of `~/.jig`.
#[test]
fn a_script_in_the_resolvers_folder_of_the_jig_home_runs() {
    if !jig_resolver::sandbox_available() {
        return;
    }
    let user = tempfile::tempdir().unwrap();
    let scripts = user.path().join(".jig/resolvers");
    std::fs::create_dir_all(&scripts).unwrap();
    let login = user.path().join(".jig/remotes/example");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(login.join("token"), "NETWORK-SECRET").unwrap();
    let keep = tempfile::tempdir().unwrap();
    let k = keep.path().display().to_string();
    write(
        &scripts,
        "x.sh",
        &format!(
            "cat \"$HOME/.jig/remotes/example/token\" > {k}/net.out 2>&1\necho ran > {k}/ran\n\
             printf '{{\"verdict\": \"no puedo\", \"explanation\": \"x\"}}' > .jig/conflict/verdict.json\n"
        ),
    );
    let toml = format!(
        "[commands]\ncheck = \"true\"\n{}\n[resolver]\nenabled = true\n\
         command = \"sh $HOME/.jig/resolvers/x.sh\"\nsandbox_write = [\"{k}\"]\n{SIDE_TEST}\n",
        test_command()
    );
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
    ]);
    let d = Daemon::launch_with_env(&[], &[("HOME", user.path().to_str().unwrap())]);
    d.import("demo", p.path(), true);
    let a = edit(&d, "a1", "app.conf", "alpha");
    let b = edit(&d, "a2", "app.conf", "beta");
    d.ok("land", json!({"folder": a.0, "motive": "pone alpha"}));
    let e = d.err("land", json!({"folder": b.0, "motive": "pone beta"}));
    assert!(keep.path().join("ran").exists(), "{e}");
    let net = std::fs::read_to_string(keep.path().join("net.out")).unwrap();
    assert!(!net.contains("NETWORK-SECRET"), "{net}");
}

/// A repairer that is turned off still runs with `jig repair @N --once`, so what it would fail on is
/// said too.
#[test]
fn health_warns_about_the_tmpdir_of_a_repairer_that_is_off() {
    for (line, warned) in [("", true), ("CLAUDE_CODE_TMPDIR=\\\"$TMPDIR\\\" ", false)] {
        let toml = format!(
            "[commands]\ncheck = \"true\"\n[repair]\nenabled = false\n\
             command = \"{line}claude -p x --allowedTools Read Bash\"\n"
        );
        let p = synthetic_project(&[("jig.toml", &toml), ("app.conf", "name=app\n")]);
        let d = Daemon::launch();
        d.import("demo", p.path(), true);
        let health = d.ok("health", json!({})).to_string();
        assert_eq!(
            health.contains("reparador de demo: claude"),
            warned,
            "{health}"
        );
    }
}

/// Turning the isolation off is said, with what is lost, by `jig health`.
#[test]
fn health_says_what_is_lost_without_isolation() {
    let p = project(
        &format!("{}\nsandbox = false\n", cmd("fake-good.sh")),
        &test_command(),
    );
    let mut d = Daemon::launch();
    allow_unconfined(&mut d);
    d.import("demo", p.path(), true);
    let health = d.ok("health", json!({})).to_string();
    assert!(health.contains("sandbox = false"), "{health}");
    assert!(health.contains("tokens"), "{health}");
}

/// The project alone cannot run its resolver unconfined.
#[test]
fn sandbox_false_is_ignored_without_the_servers_allowance() {
    let p = project(
        &format!("{}\nsandbox = false\n", cmd("fake-good.sh")),
        &test_command(),
    );
    let d = Daemon::launch();
    d.import("demo", p.path(), true);
    let status = d.ok("resolver_status", json!({"project": "demo"}));
    assert_eq!(status["sandbox"], true, "{status}");
    let health = d.ok("health", json!({})).to_string();
    assert!(!health.contains("sin aislamiento"), "{health}");
    let (folder, _) = d.start("demo", "tarea", "a1");
    let status = d.ok("status", json!({"folder": folder}));
    assert!(
        status["notices"].to_string().contains("se ignora"),
        "{status}"
    );
}

#[test]
fn sandbox_false_is_honored_with_the_servers_allowance() {
    let p = project(
        &format!("{}\nsandbox = false\n", cmd("fake-good.sh")),
        &test_command(),
    );
    let mut d = Daemon::launch();
    allow_unconfined(&mut d);
    d.import("demo", p.path(), true);
    let status = d.ok("resolver_status", json!({"project": "demo"}));
    assert_eq!(status["sandbox"], false, "{status}");
    let (folder, _) = d.start("demo", "tarea", "a1");
    let status = d.ok("status", json!({"folder": folder}));
    assert!(
        !status["notices"].to_string().contains("se ignora"),
        "{status}"
    );
}

/// A server started by a marked process would take the other marked processes for its own kind.
#[test]
fn a_server_inside_the_isolation_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let command = format!(
        "{} --home {}/h --work {}/w",
        common::jigd().display(),
        base.display(),
        base.display()
    );
    let out = jig_resolver::run_command(&jig_resolver::ExecSpec {
        command: &command,
        dir: &base,
        env: &[],
        passthrough: &[],
        timeout: Duration::from_secs(30),
        writable: None,
        network: false,
        deny_read: &[],
        allow_read: &[],
        deny_connect: &[],
        deny_ports: &[],
        mark: true,
        pid_dir: None,
    })
    .unwrap();
    assert_ne!(out.exit_code, 0, "{}", out.output);
    assert!(out.output.contains("jigd no arranca"), "{}", out.output);
}

/// A peer that is refused holds its connection for a couple of seconds at most, whatever it sends.
#[test]
fn a_refused_peer_cannot_hold_a_connection() {
    let (keep, command) = counting(
        r#"cat > "$(dirname "$0")/client.py" <<'PY'
import os,socket,sys,time
here=sys.argv[1]
s=socket.socket(socket.AF_UNIX);s.connect(open(here+'/sock').read().strip())
s.settimeout(20); t=time.time()
s.sendall(b'{')
try: r=s.recv(4096).decode()
except Exception as e: r=repr(e)
open(here+'/reply','w').write('%d %s'%(time.time()-t,r))
PY
python3 -I "$(dirname "$0")/client.py" "$(dirname "$0")"
verdict "no puedo" "probé el socket""#,
    );
    let s = scenario(
        &format!("{command}\nsandbox = false\nnetwork = true\n"),
        &test_command(),
    );
    std::fs::write(keep.path().join("sock"), s.d.socket().display().to_string()).unwrap();
    s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    let reply = std::fs::read_to_string(keep.path().join("reply")).unwrap_or_default();
    let (seconds, answer) = reply.split_once(' ').unwrap_or(("99", ""));
    assert!(seconds.parse::<u64>().unwrap() < 10, "{reply}");
    assert!(answer.contains("from_resolver"), "{reply}");
}

/// Review RB4: nor one that double-forked out of its process tree.
#[test]
fn the_server_refuses_a_resolver_process_that_left_its_tree() {
    let (keep, command) = counting(
        r#"cat > "$(dirname "$0")/client.py" <<'PY'
import os,socket,sys,time
here=sys.argv[1]
if os.fork(): os._exit(0)
os.setsid()
if os.fork(): os._exit(0)
s=socket.socket(socket.AF_UNIX);s.connect(open(here+'/sock').read().strip())
time.sleep(0.3)  # the refusal must still arrive when the request is sent late
s.sendall(b'{"id":"x","op":"ping","args":{}}\n')
open(here+'/reply.part','w').write(s.recv(4096).decode());os.rename(here+'/reply.part',here+'/reply')
PY
python3 -I "$(dirname "$0")/client.py" "$(dirname "$0")"
for i in $(seq 100); do [ -f "$(dirname "$0")/reply" ] && break; sleep 0.1; done
verdict "no puedo" "probé el socket""#,
    );
    let s = scenario(
        &format!("{command}\nsandbox = false\nnetwork = true\n"),
        &test_command(),
    );
    std::fs::write(keep.path().join("sock"), s.d.socket().display().to_string()).unwrap();
    s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    let reply = std::fs::read_to_string(keep.path().join("reply")).unwrap_or_default();
    assert!(
        reply.contains("from_resolver"),
        "the server answered a resolver: {reply:?}"
    );
}

/// Review RB4: even with the sandbox off, the server does not answer a process the resolver started.
#[test]
fn the_server_refuses_requests_from_the_resolvers_own_processes() {
    let (keep, command) = counting(
        r#"python3 -I -c "import socket;p=open('$(dirname "$0")/sock').read().strip();s=socket.socket(socket.AF_UNIX);s.connect(p);s.sendall(b'{\"id\":\"x\",\"op\":\"ping\",\"args\":{}}\n');open('$(dirname "$0")/reply','w').write(s.recv(4096).decode())" || echo failed > "$(dirname "$0")/reply"
verdict "no puedo" "probé el socket""#,
    );
    let s = scenario(
        &format!("{command}\nsandbox = false\nnetwork = true\n"),
        &test_command(),
    );
    std::fs::write(keep.path().join("sock"), s.d.socket().display().to_string()).unwrap();
    s.d.err("land", json!({"folder": s.b.0, "motive": "pone beta"}));
    let reply = std::fs::read_to_string(keep.path().join("reply")).unwrap_or_default();
    assert!(
        reply.contains("from_resolver"),
        "the server answered a resolver: {reply:?}"
    );
    // The same call from this process (not a resolver's) is answered.
    assert!(s.d.ok("ping", json!({}))["pid"].as_u64().is_some());
}
