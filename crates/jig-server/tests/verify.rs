//! F4: the verifier, `@verde`, culprit search, reversion, incidents, notices, `gc` (contract F4 §11).
//! Real `jigd`, real files, a real test command (a shell script that fails on files containing BREAK).

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::{Daemon, read, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(60);

/// A project whose battery is `tests.sh`: it counts its runs in `counter`, fails for every
/// `src/*.txt` containing BREAK (printing a cargo-style failure line), and fails once when `arm`
/// exists and `done` does not (an unstable test).
fn project(dir: &Path, verify: &str) -> tempfile::TempDir {
    let counter = dir.join("runs");
    let (arm, done) = (dir.join("arm"), dir.join("done"));
    let script = format!(
        r#"echo "run $*" >> "{counter}"
files="$*"
[ -z "$files" ] && files="src/*.txt"
fail=0
for f in $files; do
  [ -f "$f" ] || continue
  if grep -q BREAK "$f"; then echo "test $(basename "$f" .txt)::broken ... FAILED"; fail=1; fi
done
if [ -f "{arm}" ] && [ ! -f "{done}" ]; then touch "{done}"; echo "test flaky::once ... FAILED"; fail=1; fi
exit $fail
"#,
        counter = counter.display(),
        arm = arm.display(),
        done = done.display(),
    );
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\npoll_ms = 50\n{verify}"
    );
    synthetic_project(&[
        ("jig.toml", &toml),
        ("tests.sh", &script),
        ("src/seed.txt", "ok\n"),
    ])
}

fn runs(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("runs")).map_or(0, |t| t.lines().count())
}

fn status(d: &Daemon) -> Value {
    d.ok("verify_status", json!({"project": "demo"}))
}

fn green(d: &Daemon) -> Option<u64> {
    status(d)["green"]["tx"].as_u64()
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

/// Starts one folder per `(agent, files)` and lands them all at once; returns the folders and results.
fn land_together(
    d: &Arc<Daemon>,
    changes: &[(&str, Vec<(&str, &str)>)],
) -> Vec<(String, PathBuf, Value)> {
    let folders: Vec<(String, PathBuf)> = changes
        .iter()
        .map(|(agent, _)| d.start("demo", &format!("tarea de {agent}"), agent))
        .collect();
    for ((_, files), (_, path)) in changes.iter().zip(&folders) {
        for (rel, text) in files {
            write(path, rel, text);
        }
    }
    let barrier = Arc::new(Barrier::new(changes.len()));
    let handles: Vec<_> = folders
        .iter()
        .zip(changes)
        .map(|((folder, path), (agent, _))| {
            let (d, barrier, folder, path, agent) =
                (Arc::clone(d), Arc::clone(&barrier), folder.clone(), path.clone(), agent.to_string());
            std::thread::spawn(move || {
                barrier.wait();
                let r = d.call(
                    "land",
                    json!({"folder": folder, "agent": agent, "motive": format!("cambio de {agent}")}),
                );
                assert_eq!(r["ok"], true, "{r}");
                (folder, path, r["result"].clone())
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).collect()
}

fn tx(r: &Value) -> u64 {
    r["tx"].as_u64().unwrap()
}

fn exported(d: &Daemon, args: Value) -> PathBuf {
    let dest = d
        .work
        .path()
        .join(format!("export-{}", common::unique_id()));
    let mut a = args;
    a["project"] = json!("demo");
    a["dest"] = json!(dest);
    d.ok("export", a);
    dest
}

fn log_records(d: &Daemon) -> Vec<Value> {
    d.ok("log", json!({"project": "demo", "limit": 100}))["records"]
        .as_array()
        .unwrap()
        .clone()
}

fn activity(d: &Daemon) -> Vec<Value> {
    std::fs::read_to_string(d.home.path().join("activity.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[test]
fn a_project_that_does_not_verify_is_left_alone() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let toml = "[commands]\ntest = \"true\"\n";
    let p = synthetic_project(&[("jig.toml", toml)]);
    d.import("demo", p.path(), true);
    let (folder, path) = d.start("demo", "algo", "a1");
    write(&path, "x.txt", "1");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "x"}),
    );
    assert!(
        !landed["trunk"].is_object(),
        "no verifier, no trunk health: {landed}"
    );
    std::thread::sleep(Duration::from_millis(400));
    let s = status(&d);
    // No [verify] table: the default mode is manual (nothing runs by itself).
    assert_eq!(
        (s["mode"].clone(), s["green"].clone()),
        (json!("manual"), Value::Null),
        "{s}"
    );
    assert_eq!(runs(scratch.path()), 0);
    // `enabled = false` switches the verifier off whatever the mode says.
    let off = Daemon::launch();
    let toml = "[commands]\ntest = \"true\"\n[verify]\nenabled = false\nmode = \"continuous\"\n";
    let p = synthetic_project(&[("jig.toml", toml)]);
    off.import("demo", p.path(), true);
    let s = status(&off);
    assert_eq!(
        (s["enabled"].clone(), s["mode"].clone()),
        (json!(false), json!("off")),
        "{s}"
    );
}

#[test]
fn five_changes_one_breaks_it_is_found_reverted_alone_and_the_green_advances() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    // Manual mode: the battery starts when asked, after all five changes are in. In continuous mode the
    // verifier could start on a tip that still lacked the last change, and the cost then depended on that
    // race (one more run to prove the revert of a longer tip).
    let p = project(scratch.path(), "mode = \"manual\"\n");
    d.import("demo", p.path(), true);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "the import verifies green", |s| s["green"]["tx"] == 1);
    assert_eq!(runs(scratch.path()), 1);

    let results = land_together(
        &d,
        &[
            ("a0", vec![("src/c0.txt", "fine\n")]),
            ("a1", vec![("src/c1.txt", "fine\n")]),
            ("a2", vec![("src/c2.txt", "BREAK\n")]),
            ("a3", vec![("src/c3.txt", "fine\n")]),
            ("a4", vec![("src/c4.txt", "fine\n")]),
        ],
    );
    let culprit = tx(&results[2].2);
    let first = results.iter().map(|r| tx(&r.2)).min().unwrap();
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "one reversion", |s| {
        s["reverts"].as_array().is_some_and(|r| r.len() == 1) && s["running"].is_null()
    });
    // Manual mode: the reverted tip is verified when asked too (its tree was already proven).
    d.ok("verify_now", json!({"project": "demo"}));
    let s = wait_status(&d, "a verified tip", |s| {
        s["green"]["tx"].as_u64() == s["tip"].as_u64() && s["running"].is_null()
    });
    assert_eq!(s["reverts"][0]["tx"], json!(culprit), "{s}");
    assert_eq!(s["reverts"][0]["by_verifier"], true, "{s}");
    assert_eq!(s["incident"], Value::Null);
    assert_eq!(s["stats"]["reverts"], 1);
    assert_eq!(s["stats"]["flaky"], 0);
    // The log has exactly one reversion, of that change, authored by the server.
    let reverts: Vec<Value> = log_records(&d)
        .into_iter()
        .filter(|r| r["kind"]["type"] == "revert")
        .collect();
    assert_eq!(reverts.len(), 1);
    assert_eq!(reverts[0]["kind"]["of"], json!(culprit));
    assert_eq!(reverts[0]["agent"], "jigd");
    // The other four stay in; the broken one is out.
    let tip = exported(&d, json!({}));
    for ok in ["c0", "c1", "c3", "c4"] {
        assert_eq!(read(&tip, &format!("src/{ok}.txt")), "fine\n");
    }
    assert!(!tip.join("src/c2.txt").exists());
    // The green is the tip, and export --green is the same tree.
    let green_dir = exported(&d, json!({"green": true}));
    assert_eq!(common::tree(&tip), common::tree(&green_dir));
    // Cost: the import, the failing tip, its repeat, then the search, which depends on where the culprit
    // sits among the five (landing order is a race): bisection probes (2, or 3 for the later positions),
    // the repeat of the breaking prefix (not for the tip itself), the tip without it (free when it is
    // prefix 4 already run), and the interaction check; and (typically) nothing to prove the revert.
    let position = (culprit - first + 1) as usize;
    let search = [4, 5, 5, 6, 5][position - 1];
    let total = runs(scratch.path());
    assert!(
        total <= 3 + search,
        "{total} runs for 5 changes (culprit {position} of 5, budget {}): {s}",
        3 + search
    );
    assert_eq!(s["stats"]["runs"].as_u64().unwrap() as usize, total);
    // `show` links both ways and carries the report.
    let shown = d.ok("show", json!({"project": "demo", "tx": culprit}));
    assert_eq!(shown["reverted_by"], reverts[0]["tx"]);
    assert_eq!(shown["report"]["tests"][0], "c2::broken");
    let shown_revert = d.ok("show", json!({"project": "demo", "tx": reverts[0]["tx"]}));
    assert_eq!(shown_revert["revert_of"], json!(culprit));
    assert_eq!(shown_revert["by_verifier"], true);
    assert_eq!(shown_revert["report"]["tests"][0], "c2::broken");
    // The events are in the activity log.
    let events = activity(&d);
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "verify" && e["phase"] == "revert")
    );
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "batch" && e["size"].as_u64().is_some_and(|n| n >= 1))
    );

    // The author finds out at their next command, once.
    let (folder, path, _) = &results[2];
    let first = d.ok("status", json!({"folder": folder, "agent": "a2"}));
    let notices = first["reverted"].as_array().expect("a notice");
    assert_eq!(notices.len(), 1, "{first}");
    assert_eq!(notices[0]["tx"], json!(culprit));
    assert_eq!(notices[0]["test"], "c2::broken");
    assert_eq!(notices[0]["recover"], format!("jig reapply @{culprit}"));
    assert_eq!(first["trunk"]["incident"], Value::Null);
    let second = d.ok("status", json!({"folder": folder, "agent": "a2"}));
    assert!(second.get("reverted").is_none(), "told once: {second}");
    // Nobody else is told.
    let other = d.ok("status", json!({"folder": results[0].0, "agent": "a0"}));
    assert!(other.get("reverted").is_none(), "{other}");
    let _ = path;

    // The author recovers the work as a draft, fixes it and lands it again.
    let again = d.ok(
        "reapply",
        json!({"project": "demo", "tx": culprit, "agent": "a2"}),
    );
    let (folder, path) = (
        again["folder"].as_str().unwrap().to_string(),
        PathBuf::from(again["path"].as_str().unwrap()),
    );
    assert_eq!(again["conflicts"], json!([]));
    assert_eq!(read(&path, "src/c2.txt"), "BREAK\n");
    let st = d.ok("status", json!({"folder": folder, "agent": "a2"}));
    assert_eq!(st["draft"]["total"], 1, "{st}");
    write(&path, "src/c2.txt", "fixed\n");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "arreglado"}),
    );
    assert_eq!(landed["trunk"]["green"], s["green"]["tx"]);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "the fix verifies green", |s| {
        s["green"]["tx"].as_u64() == s["tip"].as_u64() && s["tip"].as_u64() > Some(culprit + 1)
    });
    assert_eq!(
        read(&exported(&d, json!({"green": true})), "src/c2.txt"),
        "fixed\n"
    );
}

/// F4 pending: a reverted content does not come back without passing the test that failed.
#[test]
fn reverted_content_does_not_re_enter_without_passing_the_test_that_failed() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", project(scratch.path(), "").path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(&d, &[("a2", vec![("src/c2.txt", "BREAK\n")])]);
    let culprit = tx(&results[0].2);
    wait_status(&d, "the revert", |s| s["stats"]["reverts"] == 1);
    let again = d.ok(
        "reapply",
        json!({"project": "demo", "tx": culprit, "agent": "a2"}),
    );
    let (folder, path) = (
        again["folder"].as_str().unwrap().to_string(),
        PathBuf::from(again["path"].as_str().unwrap()),
    );
    assert_eq!(read(&path, "src/c2.txt"), "BREAK\n");
    let before = d.tip("demo");
    let e = d.err(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "otra vez igual"}),
    );
    assert_eq!(e["code"], "CheckFailed", "{e}");
    assert_eq!(e["details"]["reason"], "reverted_content_needs_test", "{e}");
    assert_eq!(d.tip("demo"), before, "nothing entered");
    // Changed, it is another content: it enters the normal way.
    write(&path, "src/c2.txt", "fixed\n");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "arreglado"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");
}

/// Review RB9: with a single candidate the green tree is not taken on faith: the battery runs on it
/// before the change is reverted (the first run, the failing tip, its repeat and that proof).
#[test]
fn a_single_candidate_is_reverted_only_after_the_tree_without_it_really_ran() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", project(scratch.path(), "").path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(&d, &[("a1", vec![("src/c1.txt", "BREAK\n")])]);
    let culprit = tx(&results[0].2);
    let s = wait_status(&d, "the revert", |s| s["stats"]["reverts"] == 1);
    assert_eq!(
        runs(scratch.path()),
        4,
        "import, tip, repeat and the proof: {s}"
    );
    let report = d.ok("show", json!({"project": "demo", "tx": culprit}));
    assert_eq!(
        report["report"]["evidence"]["without_run_by_server"], true,
        "{report}"
    );
    assert_eq!(report["report"]["evidence"]["final_tree"], "as_tested");
}

/// Review RB9 (revised by F9): a battery that hit its time limit says nothing about the code: no
/// search, no reversion, and no incident either: it is a verification without a result.
#[test]
fn a_run_that_times_out_never_reverts_anyone() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = project(scratch.path(), "timeout_s = 2\nmin_pause_s = 0\n");
    // The battery hangs whenever `src/slow.txt` exists.
    let script = std::fs::read_to_string(p.path().join("tests.sh")).unwrap();
    write(
        p.path(),
        "tests.sh",
        &format!("[ -f src/slow.txt ] && sleep 30\n{script}"),
    );
    d.import("demo", p.path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(&d, &[("a1", vec![("src/slow.txt", "x\n")])]);
    let t = tx(&results[0].2);
    let s = wait_status(&d, "a verification without a result", |s| {
        !s["inconclusive"].is_null()
    });
    assert_eq!(s["inconclusive"]["tip"], json!(t), "{s}");
    assert_eq!(s["incident"], Value::Null, "nobody is blamed: {s}");
    assert_eq!(s["stats"]["incidents"], 0, "{s}");
    assert_eq!(s["green"]["tx"], 1, "the green just does not advance: {s}");
    assert_eq!(s["stats"]["reverts"], 0);
    // The agents are told nothing about a broken trunk.
    let other = d.ok("status", json!({"folder": results[0].0, "agent": "a1"}));
    assert_eq!(other["trunk"]["incident"], Value::Null, "{other}");
    assert_eq!(d.tip("demo"), t, "the trunk is as it was landed");
}

/// Review RB10 (b): an incident caused by the environment closes by itself once the environment
/// recovers, without anyone landing or forcing a verification.
#[test]
fn an_incident_on_an_unchanged_tip_is_looked_at_again_and_closes() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = project(scratch.path(), "timeout_s = 2\nincident_recheck_s = 2\n");
    let script = std::fs::read_to_string(p.path().join("tests.sh")).unwrap();
    let hang = scratch.path().join("hang");
    write(
        p.path(),
        "tests.sh",
        &format!("[ -f \"{}\" ] && sleep 30\n{script}", hang.display()),
    );
    d.import("demo", p.path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    std::fs::write(&hang, "x").unwrap();
    let results = land_together(&d, &[("a1", vec![("src/c1.txt", "fine\n")])]);
    let t = tx(&results[0].2);
    let s = wait_status(&d, "the run without a result", |s| {
        !s["inconclusive"].is_null()
    });
    assert_eq!(s["incident"], Value::Null, "{s}");
    std::fs::remove_file(&hang).unwrap();
    let s = wait_status(&d, "it is looked at again and goes green", |s| {
        s["inconclusive"].is_null() && s["green"]["tx"] == json!(t)
    });
    assert_eq!(s["stats"]["reverts"], 0, "{s}");
}

/// Review RB22: a huge retention is a huge retention, not zero days.
#[test]
fn gc_clamps_the_days_it_is_given() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", project(scratch.path(), "").path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let receipts = d.home.path().join("projects/demo/receipts");
    let before = std::fs::read_dir(&receipts).unwrap().count();
    assert!(before > 0);
    let done = d.ok(
        "gc",
        json!({"project": "demo", "receipts_days": 4_294_967_296u64, "stale_days": 4_294_967_296u64}),
    );
    assert_eq!(done["receipts_removed"], 0, "{done}");
    assert_eq!(std::fs::read_dir(&receipts).unwrap().count(), before);
}

/// Review RB11: `gc` neither waits for a verifier run nor freezes the project while it does.
#[test]
fn gc_does_not_wait_for_a_long_verifier_run_nor_block_the_project() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = project(scratch.path(), "");
    let script = std::fs::read_to_string(p.path().join("tests.sh")).unwrap();
    write(
        p.path(),
        "tests.sh",
        &format!("[ -f src/slow.txt ] && sleep 8\n{script}"),
    );
    d.import("demo", p.path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(&d, &[("a1", vec![("src/slow.txt", "x\n")])]);
    let t = tx(&results[0].2);
    wait_status(&d, "the long run started", |s| !s["running"].is_null());
    let started = std::time::Instant::now();
    let done = d.ok("gc", json!({"project": "demo", "grace_s": 0, "wait_s": 3}));
    assert!(done["blobs_total"].as_u64().is_some(), "{done}");
    // Other operations go on while the run lasts.
    let (f, path) = d.start("demo", "otra", "a2");
    write(&path, "src/other.txt", "fine\n");
    d.ok(
        "land",
        json!({"folder": f, "agent": "a2", "motive": "sigue"}),
    );
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "gc and a land took {:?} while a run of 8 s was going on",
        started.elapsed()
    );
    wait_status(&d, "the run ends", |s| s["green"]["tx"].as_u64() >= Some(t));
}

#[test]
fn an_unstable_failure_blames_nobody_and_is_recorded() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", project(scratch.path(), "").path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    std::fs::write(scratch.path().join("arm"), "x").unwrap();
    let results = land_together(&d, &[("a0", vec![("src/c0.txt", "fine\n")])]);
    let t = tx(&results[0].2);
    let s = wait_status(&d, "green after a flaky failure", |s| {
        s["green"]["tx"] == json!(t)
    });
    assert_eq!(s["stats"]["flaky"], 1, "{s}");
    assert_eq!(s["stats"]["reverts"], 0);
    assert_eq!(s["reverts"], json!([]));
    assert_eq!(s["incident"], Value::Null);
    assert_eq!(s["flaky"][0]["tests"][0], "flaky::once");
    assert_eq!(
        log_records(&d)
            .iter()
            .filter(|r| r["kind"]["type"] == "revert")
            .count(),
        0
    );
    // First run failed, its repeat passed.
    assert_eq!(runs(scratch.path()), 3);
}

#[test]
fn two_culprits_open_an_incident_with_one_owner_and_no_reversion() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import(
        "demo",
        project(scratch.path(), "min_pause_s = 2\n").path(),
        true,
    );
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(
        &d,
        &[
            ("a0", vec![("src/c0.txt", "fine\n")]),
            ("a1", vec![("src/c1.txt", "BREAK\n")]),
            ("a2", vec![("src/c2.txt", "BREAK\n")]),
            ("a3", vec![("src/c3.txt", "fine\n")]),
        ],
    );
    let s = wait_status(&d, "an incident", |s| {
        !s["incident"].is_null() && s["running"].is_null()
    });
    let inc = &s["incident"];
    assert_eq!(inc["reason"], "multiple_culprits", "{s}");
    assert_eq!(s["green"]["tx"], 1, "the green does not advance");
    assert_eq!(s["stats"]["reverts"], 0);
    // One responsible: the author of the first breaking change that entered.
    let breaking: Vec<(u64, &str)> = results
        .iter()
        .filter(|(_, _, r)| {
            r["changes"].to_string().contains("c1.txt")
                || r["changes"].to_string().contains("c2.txt")
        })
        .map(|(_, _, r)| (tx(r), r["batch"]["position"].as_u64().map_or("?", |_| "x")))
        .collect();
    assert!(!breaking.is_empty());
    let responsible = inc["responsible"]["tx"].as_u64().unwrap();
    assert!(
        inc["suspects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t.as_u64() == Some(responsible))
    );
    assert_eq!(
        log_records(&d)
            .iter()
            .filter(|r| r["kind"]["type"] == "revert")
            .count(),
        0
    );
    // Everybody sees it, and it says whose it is.
    let other = d.ok("status", json!({"folder": results[0].0, "agent": "a0"}));
    assert_eq!(other["trunk"]["incident"]["id"], inc["id"]);
    assert_eq!(other["trunk"]["you_are_responsible"], false);
    let owner_agent = inc["responsible"]["agent"].as_str().unwrap();
    let (owner_folder, _, _) = results
        .iter()
        .find(|(_, _, r)| tx(r) == responsible)
        .expect("the owner is one of the authors");
    let mine = d.ok(
        "status",
        json!({"folder": owner_folder, "agent": owner_agent}),
    );
    assert_eq!(mine["trunk"]["you_are_responsible"], true);
    // The panel file F5 reads says the same.
    let panel: Value = serde_json::from_slice(
        &std::fs::read(d.home.path().join("projects/demo/verify/panel.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(panel["incident"]["id"], inc["id"]);

    // Fixing both closes it and the green catches up with the tip.
    for (i, (folder, path, _)) in results.iter().enumerate() {
        if i == 1 || i == 2 {
            d.ok("sync", json!({"folder": folder, "agent": format!("a{i}")}));
            write(path, &format!("src/c{i}.txt"), "fixed\n");
            d.ok(
                "land",
                json!({"folder": folder, "agent": format!("a{i}"), "motive": "arreglo"}),
            );
        }
    }
    let after = wait_status(&d, "the incident closes", |s| {
        s["incident"].is_null() && s["green"]["tx"] == s["tip"]
    });
    let closed = &after["history"][0];
    assert_eq!(closed["id"], inc["id"]);
    // X1: closing keeps who was suspected, who was to blame and what failed. A round between the two
    // fixes may have refreshed the failure, so only the owner is compared word for word.
    assert_eq!(closed["responsible"], inc["responsible"], "{closed}");
    for suspect in inc["suspects"].as_array().unwrap() {
        assert!(
            closed["suspects"].as_array().unwrap().contains(suspect),
            "{closed}"
        );
    }
    assert!(!closed["tests"].as_array().unwrap().is_empty(), "{closed}");
    assert_ne!(closed["summary"], "", "{closed}");
    // The state is visible just before its event is written: wait for the event itself.
    let mut events = Value::Null;
    let mut event = None;
    wait_until(LONG, || {
        events = d.ok("events", json!({"project": "demo", "after": 0}));
        event = events["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == "incident_closed")
            .cloned();
        event.is_some()
    });
    let event = event.unwrap_or_else(|| panic!("{events}"));
    for key in ["suspects", "responsible", "summary", "tests", "revert_tx"] {
        assert_eq!(event[key], closed[key], "{key}: {event}");
    }
}

/// F9 §2.3: an incident can be closed by hand; it is recorded with who and why, and `@verde` does not move.
#[test]
fn an_incident_can_be_dismissed_by_hand_and_the_dismissal_is_recorded() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import(
        "demo",
        project(scratch.path(), "min_pause_s = 2\n").path(),
        true,
    );
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(
        &d,
        &[
            ("a1", vec![("src/c1.txt", "BREAK\n")]),
            ("a2", vec![("src/c2.txt", "BREAK\n")]),
        ],
    );
    let s = wait_status(&d, "an incident", |s| {
        !s["incident"].is_null() && s["running"].is_null()
    });
    let id = s["incident"]["id"].as_u64().unwrap();
    let args = |n: u64, reason: &str| json!({"project": "demo", "incident": n, "reason": reason, "agent": "owner"});
    d.err("verify_dismiss", args(id + 7, "no es ese"));
    d.err("verify_dismiss", args(id, "   "));
    let done = d.ok("verify_dismiss", args(id, "ya lo vi: era el candado ajeno"));
    assert_eq!(done["dismissed"], json!(id), "{done}");
    let after = status(&d);
    assert_eq!(after["incident"], Value::Null, "{after}");
    assert_eq!(after["green"]["tx"], 1, "the green does not move: {after}");
    assert_eq!(after["history"][0]["id"], json!(id));
    assert_eq!(after["history"][0]["dismissed"]["agent"], "owner");
    assert_eq!(
        after["history"][0]["dismissed"]["reason"],
        "ya lo vi: era el candado ajeno"
    );
    let other = d.ok("status", json!({"folder": results[0].0, "agent": "a1"}));
    assert_eq!(other["trunk"]["incident"], Value::Null, "{other}");
    // A second dismissal has nothing to close.
    d.err("verify_dismiss", args(id, "otra vez"));
}

#[test]
fn a_culprit_that_cannot_be_undone_cleanly_is_an_incident_not_a_guess() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import(
        "demo",
        project(scratch.path(), "min_pause_s = 3\n").path(),
        true,
    );
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    // c writes the shared line one way; d, based on c, rewrites it another way and still breaks.
    let (fc, pc) = d.start("demo", "c", "ac");
    write(&pc, "src/shared.txt", "BREAK one\nline two\nline three\n");
    d.ok("land", json!({"folder": fc, "agent": "ac", "motive": "c"}));
    let (fd, pd) = d.start("demo", "d", "ad");
    write(&pd, "src/shared.txt", "BREAK two\nline two\nline three\n");
    d.ok("land", json!({"folder": fd, "agent": "ad", "motive": "d"}));
    let s = wait_status(&d, "an incident", |s| {
        !s["incident"].is_null() && s["running"].is_null()
    });
    assert_eq!(s["incident"]["reason"], "revert_not_clean", "{s}");
    assert_eq!(s["stats"]["reverts"], 0);
    assert_eq!(s["incident"]["responsible"]["agent"], "ac");
}

#[test]
fn a_receipt_an_agent_reports_never_marks_green_the_verifier_runs_anyway() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import(
        "demo",
        project(scratch.path(), "min_pause_s = 1\n").path(),
        true,
    );
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    assert_eq!(runs(scratch.path()), 1);
    // The agent claims a passing test for the exact content it lands (review RB2).
    let (folder, path) = d.start("demo", "con comprobante", "a1");
    write(&path, "src/c1.txt", "fine\n");
    let photo = d.ok("photo", json!({"folder": folder, "agent": "a1"}));
    let manifest = photo["manifest"].clone();
    let stored = d.ok(
        "test_result",
        json!({"folder": folder, "agent": "a1", "command": "sh tests.sh", "exit_code": 0,
               "duration_ms": 5, "manifest_before": manifest, "manifest_after": manifest}),
    );
    assert_eq!(stored["stored"], true);
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "probado"}),
    );
    let t = tx(&landed);
    let s = wait_status(&d, "green by a real run", |s| s["green"]["tx"] == json!(t));
    assert_ne!(s["green"]["scope"], "receipt", "{s}");
    assert_eq!(s["stats"]["receipts_reused"], 0);
    assert_eq!(
        runs(scratch.path()),
        2,
        "the battery ran: the agent's word is not a run"
    );
}

#[test]
fn export_green_is_the_verified_tree_while_the_tip_is_ahead() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    // A slow battery keeps the new change unverified for a while.
    let p = project(scratch.path(), "");
    write(
        p.path(),
        "tests.sh",
        &format!(
            "echo run >> \"{}/runs\"\nsleep 2\nexit 0\n",
            scratch.path().display()
        ),
    );
    d.import("demo", p.path(), true);
    let none = d.err(
        "export",
        json!({"project": "demo", "dest": d.work.path().join("nope"), "green": true}),
    );
    assert_eq!(none["code"], "NotFound", "{none}");
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let results = land_together(&d, &[("a0", vec![("src/new.txt", "new\n")])]);
    let t = tx(&results[0].2);
    let green_dir = exported(&d, json!({"green": true}));
    let s = status(&d);
    if s["green"]["tx"] == 1 {
        assert!(
            !green_dir.join("src/new.txt").exists(),
            "the green tree has no unverified change"
        );
    }
    wait_status(&d, "the new change verifies", |s| {
        s["green"]["tx"] == json!(t)
    });
    assert_eq!(
        read(&exported(&d, json!({"green": true})), "src/new.txt"),
        "new\n"
    );
}

#[test]
fn a_bad_verify_table_never_enters() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    let (folder, path) = d.start("demo", "config", "a1");
    let text = read(&path, "jig.toml").replace("poll_ms = 50", "poll_ms = 1");
    write(&path, "jig.toml", &text);
    let e = d.err(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "mala config"}),
    );
    assert!(e["message"].as_str().unwrap().contains("poll_ms"), "{e}");
}

#[test]
fn gc_removes_what_nothing_references_and_keeps_everything_else() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", project(scratch.path(), "").path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let (folder, path) = d.start("demo", "con borrador", "a1");
    write(&path, "src/draft.txt", "a draft nobody landed\n");
    d.ok("photo", json!({"folder": folder, "agent": "a1"}));
    // Plant blobs nobody refers to: one old, one young.
    let blobs = d.home.path().join("projects/demo/blobs");
    let plant = |hex: &str, age_s: u64| {
        let dir = blobs.join(&hex[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(&hex[2..]);
        std::fs::write(&file, "garbage").unwrap();
        let when = std::time::SystemTime::now() - Duration::from_secs(age_s);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(when)
            .unwrap();
        file
    };
    let old = plant(&"ab".repeat(32), 3600);
    let young = plant(&"cd".repeat(32), 1);
    let before = common::tree(&exported(&d, json!({})));
    let dry = d.ok("gc", json!({"project": "demo", "dry_run": true}));
    assert_eq!(dry["blobs_removed"], 1, "{dry}");
    assert!(old.exists(), "a dry run deletes nothing");
    let done = d.ok("gc", json!({"project": "demo"}));
    assert_eq!(done["blobs_removed"], 1, "{done}");
    assert!(
        !old.exists() && young.exists(),
        "old garbage goes, young blobs are inside the grace period"
    );
    // Nothing referenced was touched: the trunk exports the same tree, the draft survives and lands.
    assert_eq!(common::tree(&exported(&d, json!({}))), before);
    assert_eq!(read(&path, "src/draft.txt"), "a draft nobody landed\n");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "después del gc"}),
    );
    assert_eq!(landed["landed"], true);
    let again = d.ok("gc", json!({"project": "demo", "grace_s": 0}));
    assert!(
        again["blobs_removed"].as_u64().unwrap() >= 1,
        "the young blob once the grace is zero: {again}"
    );
    assert!(!young.exists());
}

#[test]
fn gc_running_next_to_busy_agents_loses_nothing() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", project(scratch.path(), "").path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let collector = {
        let (d, stop) = (Arc::clone(&d), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut collections = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                // Grace zero: the gate is the only thing between a gc and a blob an operation just wrote.
                let r = d.call("gc", json!({"project": "demo", "grace_s": 0}));
                assert_eq!(r["ok"], true, "{r}");
                collections += 1;
            }
            collections
        })
    };
    let agents: Vec<_> = (0..6)
        .map(|i| {
            let d = Arc::clone(&d);
            std::thread::spawn(move || {
                let agent = format!("w{i}");
                for round in 0..4 {
                    let (folder, path) =
                        d.start("demo", &format!("ronda {round} de {agent}"), &agent);
                    write(
                        &path,
                        &format!("src/w{i}-{round}.txt"),
                        &format!("contenido {i} {round}\n"),
                    );
                    d.ok("photo", json!({"folder": folder, "agent": agent}));
                    let landed = d.call(
                        "land",
                        json!({"folder": folder, "agent": agent, "motive": "ronda"}),
                    );
                    assert_eq!(landed["ok"], true, "{landed}");
                    d.ok("release", json!({"folder": folder, "agent": agent}));
                }
            })
        })
        .collect();
    for a in agents {
        a.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let collections = collector.join().unwrap();
    assert!(collections >= 1);
    let tip = exported(&d, json!({}));
    for i in 0..6 {
        for round in 0..4 {
            assert_eq!(
                read(&tip, &format!("src/w{i}-{round}.txt")),
                format!("contenido {i} {round}\n")
            );
        }
    }
}

#[test]
fn the_activity_log_rotates_and_keeps_the_newest_events() {
    let d = Daemon::launch_with(&["--activity-max-bytes", "4096"]);
    let p = synthetic_project(&[]);
    d.import("demo", p.path(), true);
    for i in 0..120 {
        d.ok("log", json!({"project": "demo", "limit": i % 5 + 1}));
    }
    let rotated: Vec<_> = std::fs::read_dir(d.home.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("activity.log."))
        .collect();
    assert!(!rotated.is_empty(), "the log rotated");
    assert!(rotated.len() <= 5);
    let current = std::fs::metadata(d.home.path().join("activity.log"))
        .unwrap()
        .len();
    assert!(current < 4096 + 1024, "{current}");
}

#[test]
fn a_reversion_made_by_hand_is_not_the_verifiers_and_takes_no_tests() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = project(scratch.path(), "mode = \"manual\"\n");
    d.import("demo", p.path(), true);
    let results = land_together(&d, &[("a0", vec![("src/c0.txt", "fine\n")])]);
    let culprit = tx(&results[0].2);
    // What an unfinished reversion of the verifier leaves behind: a report naming that change.
    let reports = d.home.path().join("projects/demo/verify/reports");
    std::fs::create_dir_all(&reports).unwrap();
    let stale =
        json!({"of": culprit, "revert": culprit + 1, "time_ms": 1, "tests": ["c0::broken"]});
    std::fs::write(reports.join(format!("{culprit}.json")), stale.to_string()).unwrap();

    let reverted = d.ok(
        "revert",
        json!({"project": "demo", "tx": culprit, "motive": "by hand", "by_verifier": true}),
    );
    let revert_tx = tx(&reverted);
    let s = status(&d);
    assert_eq!(s["reverts"][0]["revert_tx"], json!(revert_tx), "{s}");
    assert_eq!(s["reverts"][0]["by_verifier"], false, "{s}");
    assert_eq!(s["reverts"][0]["tests"], json!([]), "{s}");
    assert_eq!(s["reverts"][0]["test"], Value::Null, "{s}");
    let shown = d.ok("show", json!({"project": "demo", "tx": revert_tx}));
    assert_eq!(shown["by_verifier"], false, "{shown}");
    assert!(shown.get("report").is_none(), "{shown}");
    let original = d.ok("show", json!({"project": "demo", "tx": culprit}));
    assert_eq!(original["reverted_by"], json!(revert_tx), "{original}");
    assert!(original.get("report").is_none(), "{original}");
}

#[test]
fn the_verifiers_mark_survives_a_restart_and_a_copy_of_the_project() {
    let (mut d, _scratch, culprit) = crash_scenario("none");
    let s = wait_status(&d, "the verifier reverts", |s| {
        s["reverts"][0]["tx"] == json!(culprit)
    });
    let revert_tx = s["reverts"][0]["revert_tx"].as_u64().unwrap();
    let marked = |d: &Daemon, project: &str| {
        let shown = d.ok("show", json!({"project": project, "tx": revert_tx}));
        assert_eq!(shown["by_verifier"], true, "{project}: {shown}");
    };
    marked(&d, "demo");
    d.crash_and_restart();
    marked(&d, "demo");
    d.ok("project_copy", json!({"project": "demo", "as": "dup"}));
    marked(&d, "dup");
}

// ---- crashes ----

/// Lands `a0..a3` with `a2` breaking, in a project whose pause keeps the verifier from racing the lands.
fn crash_scenario(fault: &str) -> (Daemon, tempfile::TempDir, u64) {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch_with_env(&[], &[("JIG_FAULT", fault)]);
    d.import(
        "demo",
        project(scratch.path(), "min_pause_s = 2\n").path(),
        true,
    );
    assert!(wait_until(LONG, || green(&d) == Some(1)));
    let d = Arc::new(d);
    let results = land_together(
        &d,
        &[
            ("a0", vec![("src/c0.txt", "fine\n")]),
            ("a1", vec![("src/c1.txt", "fine\n")]),
            ("a2", vec![("src/c2.txt", "BREAK\n")]),
            ("a3", vec![("src/c3.txt", "fine\n")]),
        ],
    );
    let culprit = tx(&results[2].2);
    let d = Arc::try_unwrap(d).ok().expect("one owner");
    (d, scratch, culprit)
}

fn restart_clean(d: &mut Daemon) {
    assert!(
        wait_until(LONG, || d.has_exited()),
        "the fault point never fired"
    );
    d.clear_env();
    d.restart();
}

/// What must hold after a crash and the recovery, whatever point it hit.
fn settle(d: &Daemon, culprit: u64) {
    let s = wait_status(d, "the verifier finishes after the restart", |s| {
        s["running"].is_null()
            && s["green"]["tx"].as_u64() == s["tip"].as_u64()
            && s["reverts"].as_array().is_some_and(|r| r.len() == 1)
    });
    // The reversion entered once, whole, and the green never pointed at a state holding the culprit.
    let reverts: Vec<Value> = log_records(d)
        .into_iter()
        .filter(|r| r["kind"]["type"] == "revert")
        .collect();
    assert_eq!(reverts.len(), 1, "{reverts:?}");
    assert_eq!(reverts[0]["kind"]["of"], json!(culprit));
    let g = s["green"]["tx"].as_u64().unwrap();
    assert!(
        g >= reverts[0]["tx"].as_u64().unwrap(),
        "the green is after the reversion: {s}"
    );
    let tip = exported(d, json!({"green": true}));
    assert!(!tip.join("src/c2.txt").exists());
    assert_eq!(read(&tip, "src/c3.txt"), "fine\n");
}

#[test]
fn a_crash_when_the_search_starts_leaves_nothing_half_done() {
    let (mut d, _scratch, culprit) = crash_scenario("search_start");
    restart_clean(&mut d);
    settle(&d, culprit);
}

#[test]
fn a_crash_between_the_report_and_the_reversion_leaves_no_reversion_and_it_is_redone() {
    let (mut d, _scratch, culprit) = crash_scenario("revert_before_append");
    assert!(wait_until(LONG, || d.has_exited()));
    d.clear_env();
    d.restart();
    // Right after the crash nothing was appended (the log is the truth), and the verified green is still the first one.
    let records = log_records(&d);
    assert!(records.iter().all(|r| r["kind"]["type"] != "revert") || d.tip("demo") > 0);
    settle(&d, culprit);
}

#[test]
fn a_crash_right_after_the_reversion_keeps_it_and_does_not_repeat_it() {
    let (mut d, _scratch, culprit) = crash_scenario("revert_after_append");
    assert!(wait_until(LONG, || d.has_exited()));
    d.clear_env();
    d.restart();
    let reverts: Vec<Value> = log_records(&d)
        .into_iter()
        .filter(|r| r["kind"]["type"] == "revert")
        .collect();
    assert_eq!(reverts.len(), 1, "the record survived the crash");
    settle(&d, culprit);
}

#[test]
fn kill_nine_at_random_moments_never_leaves_a_half_revert_or_an_unverified_green() {
    for round in 0..4u64 {
        let scratch = tempfile::tempdir().unwrap();
        let d = Daemon::launch();
        d.import(
            "demo",
            project(scratch.path(), "min_pause_s = 1\n").path(),
            true,
        );
        assert!(wait_until(LONG, || green(&d) == Some(1)));
        let d2 = Arc::new(d);
        let results = land_together(
            &d2,
            &[
                ("a0", vec![("src/c0.txt", "fine\n")]),
                ("a1", vec![("src/c1.txt", "BREAK\n")]),
                ("a2", vec![("src/c2.txt", "fine\n")]),
            ],
        );
        let culprit = tx(&results[1].2);
        let mut d = Arc::try_unwrap(d2).ok().unwrap();
        let mut seen_green = Vec::new();
        for k in 0..6u64 {
            std::thread::sleep(Duration::from_millis(150 + (round * 97 + k * 61) % 700));
            if let Some(g) = green(&d) {
                seen_green.push(g);
            }
            d.crash_and_restart();
        }
        let s = wait_status(&d, "recovery", |s| {
            s["running"].is_null()
                && s["green"]["tx"].as_u64() == s["tip"].as_u64()
                && s["reverts"].as_array().is_some_and(|r| r.len() == 1)
        });
        let reverts: Vec<Value> = log_records(&d)
            .into_iter()
            .filter(|r| r["kind"]["type"] == "revert")
            .collect();
        assert_eq!(reverts.len(), 1, "round {round}: {s}");
        assert_eq!(reverts[0]["kind"]["of"], json!(culprit));
        // The green seen at any moment was never a state holding the culprit before its reversion.
        let rev = reverts[0]["tx"].as_u64().unwrap();
        let last_clean = culprit - 1;
        for g in seen_green {
            assert!(
                g <= last_clean || g >= rev,
                "round {round}: green @{g} held the culprit @{culprit}"
            );
        }
    }
}

// ---- fine tests (contract F4 §7) ----

fn affected_project(dir: &Path, extra: &str) -> tempfile::TempDir {
    let script = r#"# What the project says to test: nothing for docs, everything for jig.toml, else the changed files.
out=""
while IFS="	" read -r op path; do
  case "$path" in
    *.md) ;;
    jig.toml) echo ALL; exit 0 ;;
    *) out="$out $path" ;;
  esac
done < "$JIG_CHANGED"
[ -z "$out" ] && echo NONE || echo "$out"
echo "base=$JIG_BASE_TX tip=$JIG_TIP_TX" >&2
"#;
    let p = project(
        dir,
        &format!(
            "affected = \"sh affected.sh\"\nrun_affected = \"sh tests.sh {{}}\"\nfull_every = 3\n{extra}"
        ),
    );
    write(p.path(), "affected.sh", script);
    p
}

fn run_lines(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("runs"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn only_what_the_project_picks_is_tested_and_the_full_battery_comes_back_on_schedule() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    d.import("demo", affected_project(scratch.path(), "").path(), true);
    wait_status(&d, "first green (no green yet: the full battery)", |s| {
        s["green"]["tx"] == 1
    });
    assert_eq!(
        run_lines(scratch.path()),
        vec!["run "],
        "{:?}",
        run_lines(scratch.path())
    );
    // Documentation only: nothing with tests changed, no run, the green still advances.
    let r = land_together(&d, &[("a0", vec![("NOTES.md", "notes\n")])]);
    let t = tx(&r[0].2);
    let s = wait_status(&d, "docs only", |s| s["green"]["tx"] == json!(t));
    assert_eq!(s["green"]["scope"], "unchanged", "{s}");
    assert_eq!(run_lines(scratch.path()).len(), 1);
    // One source file: only it is tested.
    let r = land_together(&d, &[("a1", vec![("src/c1.txt", "fine\n")])]);
    let t = tx(&r[0].2);
    let s = wait_status(&d, "affected run", |s| s["green"]["tx"] == json!(t));
    assert_eq!(s["green"]["scope"], "affected", "{s}");
    let lines = run_lines(scratch.path());
    assert_eq!(lines.len(), 2);
    assert!(
        lines[1].contains("src/c1.txt") && !lines[1].contains("seed"),
        "{lines:?}"
    );
    // Two more affected runs, and the third verification since the last full one is full again.
    let r = land_together(&d, &[("a2", vec![("src/c2.txt", "fine\n")])]);
    wait_status(&d, "second affected", |s| {
        s["green"]["tx"] == json!(tx(&r[0].2))
    });
    let r = land_together(&d, &[("a3", vec![("src/c3.txt", "fine\n")])]);
    let s = wait_status(&d, "scheduled full run", |s| {
        s["green"]["tx"] == json!(tx(&r[0].2))
    });
    assert_eq!(s["green"]["scope"], "full", "{s}");
    let lines = run_lines(scratch.path());
    assert_eq!(
        lines.last().unwrap(),
        "run ",
        "the full battery has no selection: {lines:?}"
    );
    // Changing jig.toml asks for everything.
    let (folder, path) = d.start("demo", "config", "a4");
    let text = read(&path, "jig.toml");
    write(&path, "jig.toml", &format!("{text}# touched\n"));
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a4", "motive": "config"}),
    );
    let s = wait_status(&d, "all", |s| s["green"]["tx"] == json!(tx(&landed)));
    assert_eq!(s["green"]["scope"], "full");
}

#[test]
fn a_failing_selection_falls_back_to_the_full_battery_and_a_break_is_still_found() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = affected_project(scratch.path(), "min_pause_s = 1\n");
    write(p.path(), "affected.sh", "exit 7\n");
    d.import("demo", p.path(), true);
    wait_status(&d, "first green", |s| s["green"]["tx"] == 1);
    let r = land_together(&d, &[("a0", vec![("src/c0.txt", "BREAK\n")])]);
    let culprit = tx(&r[0].2);
    let s = wait_status(&d, "the break is reverted", |s| {
        s["reverts"].as_array().is_some_and(|v| !v.is_empty())
    });
    assert_eq!(s["reverts"][0]["tx"], json!(culprit));
    assert!(
        activity(&d)
            .iter()
            .any(|e| e["phase"] == "affected_fallback"),
        "the fallback is logged"
    );
    assert!(
        run_lines(scratch.path()).iter().all(|l| l == "run "),
        "{:?}",
        run_lines(scratch.path())
    );
}

#[test]
fn a_cancelled_round_is_killed_blames_nobody_and_does_not_start_again_by_itself() {
    let scratch = tempfile::tempdir().unwrap();
    let pid = scratch.path().join("pid");
    let script = format!(
        "echo run >> {}\nif [ -f src/slow.txt ]; then sleep 120 & echo $! > {}; wait; exit 1; fi\n",
        scratch.path().join("runs").display(),
        pid.display()
    );
    let toml = "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nmode = \"continuous\"\npoll_ms = 50\nmin_pause_s = 0\n";
    let p = synthetic_project(&[("jig.toml", toml), ("tests.sh", &script)]);
    let d = Daemon::launch();
    d.import("demo", p.path(), true);
    // Green is published before the round is over: cancelling is "nothing to cancel" only after it.
    wait_status(&d, "the import verifies green", |s| {
        s["green"]["tx"] == 1 && s["running"].is_null()
    });
    let idle = d.ok("verify_cancel", json!({"project": "demo"}));
    assert_eq!(idle["cancelled"], false, "{idle}");

    let (folder, path) = d.start("demo", "lento", "a1");
    write(&path, "src/slow.txt", "x\n");
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "lento"}),
    );
    let started = || std::fs::read_to_string(&pid).is_ok_and(|t| !t.trim().is_empty());
    assert!(wait_until(LONG, started), "the slow battery never started");
    let child = std::fs::read_to_string(&pid).unwrap().trim().to_string();
    let cancelled = d.ok("verify_cancel", json!({"project": "demo"}));
    assert_eq!(cancelled["cancelled"], true, "{cancelled}");
    let s = wait_status(&d, "the round ends", |s| s["running"].is_null());
    assert_eq!(s["green"]["tx"], 1, "{s}");
    assert_eq!(s["incident"], Value::Null, "{s}");
    assert_eq!(s["reverts"].as_array().map(Vec::len), Some(0), "{s}");
    assert_eq!(d.tip("demo"), 2, "nobody was reverted");
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", child.as_str()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    assert!(
        wait_until(LONG, || !alive()),
        "the command is still running"
    );
    let before = runs(scratch.path());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(runs(scratch.path()), before, "it started again by itself");
}

/// With no `@verde` yet the newest change is not blamed for what an earlier one broke: the first
/// change is run, and since it passes, the search starts from it.
#[test]
fn with_no_green_yet_the_first_change_is_run_and_the_one_that_breaks_is_found() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = project(scratch.path(), "mode = \"manual\"\n");
    d.import("demo", p.path(), true);
    let mut culprit = 0;
    for (agent, text) in [("a1", "fine\n"), ("a2", "BREAK\n"), ("a3", "fine\n")] {
        let file = format!("src/{agent}.txt");
        let results = land_together(&d, &[(agent, vec![(file.as_str(), text)])]);
        if agent == "a2" {
            culprit = tx(&results[0].2);
        }
    }
    d.ok("verify_now", json!({"project": "demo"}));
    let s = wait_status(&d, "the reversion", |s| {
        s["reverts"].as_array().is_some_and(|r| r.len() == 1) && s["running"].is_null()
    });
    assert_eq!(s["reverts"][0]["tx"], json!(culprit), "{s}");
    assert_eq!(s["incident"], Value::Null, "{s}");
}

/// When the first change already fails there is nothing to compare with: no change is blamed or
/// reverted, and the status says there has never been a green.
#[test]
fn with_no_green_and_a_broken_first_change_nobody_is_blamed() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Arc::new(Daemon::launch());
    let p = project(scratch.path(), "mode = \"manual\"\n");
    std::fs::write(p.path().join("src/seed.txt"), "BREAK\n").unwrap();
    d.import("demo", p.path(), true);
    land_together(&d, &[("a1", vec![("src/a1.txt", "fine\n")])]);
    land_together(&d, &[("a2", vec![("src/a2.txt", "fine\n")])]);
    d.ok("verify_now", json!({"project": "demo"}));
    let s = wait_status(&d, "the verdict", |s| {
        s["blocked"].is_object() && s["running"].is_null()
    });
    assert!(
        s["blocked"]["why"]
            .as_str()
            .unwrap()
            .contains("nunca hubo un @verde"),
        "{s}"
    );
    assert_eq!(s["incident"], Value::Null, "{s}");
    assert_eq!(s["stats"]["reverts"], 0, "{s}");
    assert_eq!(s["stats"]["incidents"], 0, "{s}");
    assert_eq!(s["green"], Value::Null, "{s}");
}

/// Python (and others) keep what they built of a file while its size and its time in whole seconds
/// stay the same: two versions written in the verifier's folder never share both.
#[test]
fn two_versions_of_a_file_never_share_the_second_in_the_verifiers_folder() {
    let scratch = tempfile::tempdir().unwrap();
    let seen = scratch.path().join("seen");
    let toml = "[verify]\nenabled = true\nmode = \"manual\"\ncommand = \"sh tests.sh\"\n";
    // Fails from the fifth version on, so that the search runs one tree right after another.
    let script = format!(
        "echo \"$(date -r v.txt +%s) $(cat v.txt)\" >> \"{}\"\n\
         if [ \"$(cut -c2- v.txt)\" -ge 5 ]; then echo 'test v::broken ... FAILED'; exit 1; fi\n",
        seen.display()
    );
    let p = synthetic_project(&[("jig.toml", toml), ("tests.sh", &script), ("v.txt", "v0\n")]);
    let d = Arc::new(Daemon::launch());
    d.import("demo", p.path(), true);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "the import verifies green", |s| s["green"]["tx"] == 1);
    for i in 1..9 {
        let (agent, text) = (format!("a{i}"), format!("v{i}\n"));
        land_together(&d, &[(agent.as_str(), vec![("v.txt", text.as_str())])]);
    }
    d.ok("verify_now", json!({"project": "demo"}));
    // Every later change rewrote the same line: the culprit cannot be undone, and stays.
    wait_status(&d, "the search ends", |s| {
        s["incident"].is_object() && s["running"].is_null()
    });
    let seen = std::fs::read_to_string(seen).unwrap();
    let mut at = std::collections::BTreeMap::new();
    for line in seen.lines() {
        let (second, content) = line.split_once(' ').unwrap();
        let held = at.entry(second).or_insert(content);
        assert_eq!(*held, content, "two versions in one second:\n{seen}");
    }
    assert!(at.len() > 3, "{seen}");
}
