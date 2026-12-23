//! F11: the repairer in the real server (docs/F11-CONTRATO.md §8). Real `jigd`, real files, real `check`
//! and tests, the verifier reverting for real; the repairers are the `fake-repair-*.sh` scripts (no model is
//! ever called).

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Daemon, read, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(90);

fn resolvers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers")
}

/// `command = "sh <resolvers>/<script> <args>"`.
fn cmd(script: &str) -> String {
    format!("command = \"sh {}/{script}\"", resolvers().display())
}

/// A project whose battery is `tests.sh`: with no names it runs every `tests/*_test.sh` (as `<name>::checks`),
/// with names only those; a test fails when its script exits non-zero (printing a cargo-style failure).
/// `runs` (outside the project) counts every run. `extra` is appended to `jig.toml`.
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
        runs = scratch.join("runs").display()
    );
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {{tests_space}}\"\n{extra}\n"
    );
    synthetic_project(&[
        ("jig.toml", &toml),
        ("tests.sh", &script),
        ("src/seed.txt", "ok\n"),
    ])
}

fn repair_table(script_and_args: &str, more: &str) -> String {
    format!(
        "[repair]\nenabled = true\n{}\ntimeout_s = 120\n{more}\n",
        cmd(script_and_args)
    )
}

/// The import is verified and green: the first failure has a baseline to be compared with.
fn baseline(d: &Daemon) {
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(
        wait_until(LONG, || status(d)["green"]["tx"] == 1),
        "{}",
        status(d)
    );
}

fn status(d: &Daemon) -> Value {
    d.ok("verify_status", json!({"project": "demo"}))
}

fn job(d: &Daemon, of: u64) -> Option<Value> {
    status(d)["repairs"]
        .as_array()?
        .iter()
        .find(|j| j["of"] == of)
        .cloned()
}

fn wait_job(d: &Daemon, of: u64, what: &str, mut ok: impl FnMut(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    let reached = wait_until(LONG, || {
        last = job(d, of).unwrap_or(Value::Null);
        !last.is_null() && ok(&last)
    });
    assert!(reached, "{what}: {last} / {}", status(d));
    last
}

fn finished(j: &Value) -> bool {
    !matches!(j["status"].as_str(), Some("queued" | "running"))
}

/// A folder that adds the test `name` (it fails while its source has BREAK) and the broken source; lands it.
fn land_broken(d: &Daemon, agent: &str, name: &str) -> u64 {
    let (folder, path) = d.start("demo", &format!("poner {name}"), agent);
    write(&path, &format!("src/{name}.txt"), "BREAK\n");
    write(
        &path,
        &format!("tests/{name}_test.sh"),
        &format!("# checks\nif grep -q BREAK src/{name}.txt; then exit 1; fi\n"),
    );
    let r = d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": format!("agrega {name}")}),
    );
    r["tx"].as_u64().unwrap()
}

/// Verifies the tip and waits until it was reverted: returns the revert's tx.
fn verify_until_reverted(d: &Daemon, of: u64) -> u64 {
    d.ok("verify_now", json!({"project": "demo"}));
    let mut revert = 0;
    let reached = wait_until(LONG, || {
        revert = status(d)["reverts"]
            .as_array()
            .and_then(|r| r.iter().find(|v| v["tx"] == of))
            .and_then(|v| v["revert_tx"].as_u64())
            .unwrap_or(0);
        revert != 0
    });
    assert!(reached, "@{of} was never reverted: {}", status(d));
    revert
}

fn trunk_text(d: &Daemon, path: &str) -> Option<String> {
    let cat = d.call("cat", json!({"project": "demo", "path": path}));
    if cat["ok"] != true {
        return None;
    }
    std::fs::read_to_string(cat["result"]["blob"].as_str()?).ok()
}

fn record(d: &Daemon, tx: u64) -> Value {
    d.ok("show", json!({"project": "demo", "tx": tx}))
}

fn link_to(card: &Value, kind: &str) -> Option<u64> {
    card["links"]["out"]
        .as_array()?
        .iter()
        .find(|l| l["kind"] == kind)
        .and_then(|l| l["to"].as_u64().or(l["tx"].as_u64()))
}

fn leftover_packages(d: &Daemon) -> bool {
    let dir = d.work.path().join("demo").join(".resolve");
    dir.is_dir() && std::fs::read_dir(dir).unwrap().next().is_some()
}

/// The reasons of every attempt of the job.
fn reasons(j: &Value) -> Vec<String> {
    j["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["reason"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn it_is_off_by_default_and_nothing_changes() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(scratch.path(), "");
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let r = verify_until_reverted(&d, n);
    // The reversion is what it always was, and no repair was ever queued.
    assert_eq!(r, n + 1);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(d.tip("demo"), n + 1);
    assert!(status(&d)["repairs"].as_array().unwrap().is_empty());
    assert!(!leftover_packages(&d));
    // The manual command says how to turn it on.
    let e = d.err("repair", json!({"project": "demo", "tx": n}));
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    assert!(e["message"].as_str().unwrap().contains("[repair]"), "{e}");
    assert!(e["message"].as_str().unwrap().contains("--once"), "{e}");
    assert_eq!(e["details"]["reason"], "repair_off");
}

#[test]
fn a_repair_that_fixes_enters_as_a_normal_change_with_its_links_and_what_the_server_checked() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(scratch.path(), &repair_table("fake-repair-good.sh", ""));
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    // The reversion came first and the trunk was healthy right after it: nobody waited for the repair.
    let j = wait_job(&d, n, "the repair enters", finished);
    assert_eq!(j["status"], "entered", "{j}");
    let tx = j["tx"].as_u64().unwrap();
    assert!(tx > revert);
    // What entered is a normal change by the repairer, linked both ways.
    let card = record(&d, tx);
    assert_eq!(card["kind"]["type"], "land", "{card}");
    assert_eq!(card["agent_says"]["agent"], "jig-repair");
    assert_eq!(link_to(&card, "reapplies"), Some(n));
    assert_eq!(link_to(&card, "repairs"), Some(revert));
    assert!(
        card["agent_says"]["motive"]
            .as_str()
            .unwrap()
            .contains("agrega c1")
    );
    assert_eq!(trunk_text(&d, "src/c1.txt").as_deref(), Some("FIXED\n"));
    assert!(trunk_text(&d, "tests/c1_test.sh").is_some());
    // The block of what the server checked itself.
    let saw = &card["server_saw"]["repair"];
    assert_eq!(saw["of"], n, "{card}");
    assert_eq!(saw["revert_tx"], revert);
    let names: Vec<&str> = saw["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["check", "rerun"], "{saw}");
    assert!(
        saw["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["ok"] == true)
    );
    assert_eq!(saw["rerun"]["scope"], "narrow");
    assert!(
        saw["rerun"]["command"]
            .as_str()
            .unwrap()
            .ends_with("c1::checks"),
        "{saw}"
    );
    assert_eq!(saw["tests"], json!(["c1::checks"]));
    // The reverted change shows its repair too.
    let original = record(&d, n);
    assert_eq!(original["reverted_by"], revert);
    let incoming: Vec<(String, u64)> = record(&d, revert)["links"]["in"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["kind"].as_str().unwrap().to_string(),
                l["tx"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(
        incoming.contains(&("repairs".to_string(), tx)),
        "{incoming:?}"
    );
    // The runs were narrow: the repair never ran the whole battery by itself.
    let runs = std::fs::read_to_string(scratch.path().join("runs")).unwrap();
    assert!(runs.lines().any(|l| l == "run c1::checks"), "{runs}");
    // The verifier verifies the repair like any change: it is green again.
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(wait_until(LONG, || status(&d)["green"]["tx"].as_u64() == Some(tx)));
    assert!(status(&d)["incident"].is_null());
    // The panel line says how it ended.
    assert!(
        job(&d, n).unwrap()["line"]
            .as_str()
            .unwrap()
            .contains("entró")
    );
    // No package or process was left behind.
    assert!(!leftover_packages(&d));
    // The repairer's folder is free again.
    let folders = d.ok("folders", json!({"project": "demo"}));
    assert!(
        folders["folders"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["state"] != "busy" || f["agent"] != "jig-repair"),
        "{folders}"
    );
}

#[test]
fn a_repair_that_does_not_fix_is_rejected_warned_and_not_tried_again_by_itself() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &repair_table("fake-repair-nofix.sh", "max_attempts = 2"),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "the repair fails", finished);
    assert_eq!(j["status"], "failed", "{j}");
    assert_eq!(reasons(&j), ["rerun_failed", "rerun_failed"], "{j}");
    assert_eq!(j["reason"], "rerun_failed");
    // Nothing entered and the reversion stands.
    assert_eq!(d.tip("demo"), revert);
    // The warning says what happened and how to go on by hand.
    let line = j["line"].as_str().unwrap();
    assert!(
        line.contains(&format!("reparación de @{n} falló")),
        "{line}"
    );
    assert!(line.contains(&format!("jig reapply @{n}")), "{line}");
    // It is not tried again: another verification round changes nothing.
    d.ok("verify_now", json!({"project": "demo"}));
    std::thread::sleep(Duration::from_millis(1500));
    let again = job(&d, n).unwrap();
    assert_eq!(again["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(status(&d)["repairs"].as_array().unwrap().len(), 1);
    assert_eq!(d.tip("demo"), revert);
    assert!(!leftover_packages(&d));
}

#[test]
fn a_repair_that_cheats_is_rejected_for_what_it_did() {
    for (script, reason) in [
        ("fake-repair-cheat-delete.sh", "test_deleted"),
        ("fake-repair-cheat-skip.sh", "test_disabled"),
        ("fake-repair-cheat-rename.sh", "test_vanished"),
        ("fake-repair-empty.sh", "empty_diff"),
        ("fake-repair-config.sh", "forbidden_path"),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let d = Daemon::launch();
        let p = project(scratch.path(), &repair_table(script, ""));
        d.import("demo", p.path(), true);
        baseline(&d);
        let n = land_broken(&d, "a1", "c1");
        let revert = verify_until_reverted(&d, n);
        let j = wait_job(&d, n, script, finished);
        assert_eq!(j["status"], "failed", "{script}: {j}");
        assert_eq!(j["reason"], reason, "{script}: {j}");
        assert_eq!(d.tip("demo"), revert, "{script}: nothing entered");
    }
}

#[test]
fn a_project_may_let_the_repair_change_the_tests() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &repair_table("fake-repair-cheat-skip.sh", "allow_test_changes = true"),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "allowed", finished);
    assert_eq!(j["status"], "entered", "{j}");
    let card = record(&d, j["tx"].as_u64().unwrap());
    assert_eq!(card["server_saw"]["repair"]["allow_test_changes"], true);
    assert_eq!(
        card["server_saw"]["repair"]["test_files_touched"],
        json!(["tests/c1_test.sh"])
    );
}

#[test]
fn the_repairer_saying_it_cannot_or_that_the_test_is_wrong_is_reported() {
    for (script, reason, attempts) in [
        ("fake-repair-cannot.sh", "cannot", 2),
        ("fake-repair-wrong-test.sh", "test_wrong", 1),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let d = Daemon::launch();
        let p = project(scratch.path(), &repair_table(script, "max_attempts = 2"));
        d.import("demo", p.path(), true);
        baseline(&d);
        let n = land_broken(&d, "a1", "c1");
        verify_until_reverted(&d, n);
        let j = wait_job(&d, n, script, finished);
        assert_eq!(j["status"], "failed", "{script}: {j}");
        assert_eq!(j["reason"], reason);
        assert_eq!(j["attempts"].as_array().unwrap().len(), attempts, "{j}");
    }
}

#[test]
fn a_repairer_that_runs_out_of_time_stops_and_leaves_nothing_running() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    // The seconds the repairer sleeps, unique to this test process: `pgrep` sees the whole machine.
    let marker = format!("7333.{}", std::process::id());
    let p = project(
        scratch.path(),
        &format!(
            "[repair]\nenabled = true\n{}\ntimeout_s = 2\nmax_attempts = 2\n",
            cmd(&format!("fake-repair-slow.sh {marker}"))
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    let started = Instant::now();
    let j = wait_job(&d, n, "timeout", finished);
    assert_eq!(j["status"], "failed", "{j}");
    assert_eq!(j["reason"], "timeout");
    // A timeout ends the repair: no second attempt.
    assert_eq!(j["attempts"].as_array().unwrap().len(), 1, "{j}");
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(d.tip("demo"), revert);
    assert!(!leftover_packages(&d));
    let pgrep = std::process::Command::new("pgrep")
        .args(["-f", &format!("sleep {marker}")])
        .output()
        .unwrap();
    assert!(pgrep.stdout.is_empty(), "the repairer's children are gone");
}

#[test]
fn a_manual_repair_works_with_the_automatic_one_off_and_after_a_failed_one() {
    let scratch = tempfile::tempdir().unwrap();
    let gate = scratch.path().join("gate");
    let d = Daemon::launch();
    // `[repair]` is off; the resolver's command is the repairer's (`--once` takes it).
    let p = project(
        scratch.path(),
        &format!(
            "[resolver]\nenabled = false\ncommand = \"sh {}/fake-repair-gated.sh {}\"\n",
            resolvers().display(),
            gate.display()
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    std::thread::sleep(Duration::from_millis(400));
    assert!(job(&d, n).is_none(), "nothing automatic");
    // First try: the gate is closed, the repairer does not fix it.
    let queued = d.ok("repair", json!({"project": "demo", "tx": n, "once": true}));
    assert_eq!(queued["queued"], true, "{queued}");
    assert_eq!(queued["trigger"], "once");
    let failed = wait_job(&d, n, "first try", finished);
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["trigger"], "once");
    assert_eq!(d.tip("demo"), revert);
    // Second try, by hand again (also naming the reverting change): the gate is open now.
    std::fs::write(&gate, "x").unwrap();
    let queued = d.ok(
        "repair",
        json!({"project": "demo", "tx": revert, "once": true}),
    );
    assert_eq!(queued["of"], n);
    let entered = wait_job(&d, n, "second try", |j| {
        finished(j) && j["status"] == "entered"
    });
    assert!(entered["tx"].as_u64().unwrap() > revert);
    // A change that is already repaired is not repaired twice.
    let e = d.err("repair", json!({"project": "demo", "tx": n, "once": true}));
    assert_eq!(e["details"]["reason"], "already_repaired", "{e}");
    // Only reverted changes are repaired.
    let e = d.err("repair", json!({"project": "demo", "tx": 1, "once": true}));
    assert_eq!(e["code"], "InvalidArgument", "{e}");
}

#[test]
fn a_change_that_no_longer_reapplies_is_reported_and_the_repairer_is_never_launched() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &format!(
            "[resolver]\nenabled = false\n{}\n",
            cmd("fake-repair-good.sh")
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    // Somebody takes the same path with other content: the change cannot be laid over the trunk.
    let (folder, path) = d.start("demo", "otro c1", "a2");
    write(&path, "src/c1.txt", "otra cosa\n");
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "c1 distinto"}),
    );
    let tip = d.tip("demo");
    d.ok("repair", json!({"project": "demo", "tx": n, "once": true}));
    let j = wait_job(&d, n, "conflict", finished);
    assert_eq!(j["status"], "failed", "{j}");
    assert_eq!(j["reason"], "reapply_conflicts");
    assert!(j["detail"].as_str().unwrap().contains("src/c1.txt"), "{j}");
    // The agent never ran: no verdict, no checks.
    assert!(j["attempts"][0]["verdict"].is_null());
    assert!(j["attempts"][0]["checks"].as_array().unwrap().is_empty());
    assert_eq!(d.tip("demo"), tip);
    assert!(!leftover_packages(&d));
}

#[test]
fn nobody_waits_for_a_repair_and_the_same_change_is_never_repaired_twice_at_once() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &format!(
            "[repair]\nenabled = true\ncommand = \"sh {}/fake-repair-delayed.sh 5\"\ntimeout_s = 120\n",
            resolvers().display()
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    wait_job(&d, n, "running", |j| j["status"] == "running");
    // A second request for the same change does not start another repairer.
    let again = d.ok("repair", json!({"project": "demo", "tx": n}));
    assert_eq!(again["queued"], false, "{again}");
    assert_eq!(again["already"], true);
    // Someone else's `land` goes through while the repairer works.
    let (folder, path) = d.start("demo", "otra cosa", "a2");
    write(&path, "docs/nota.txt", "hola\n");
    let started = Instant::now();
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "una nota"}),
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the land waited {:?}",
        started.elapsed()
    );
    assert!(landed["tx"].as_u64().unwrap() > revert);
    // The repair still ends well, on top of the other change.
    let j = wait_job(&d, n, "enters", finished);
    assert_eq!(j["status"], "entered", "{j}");
    assert!(trunk_text(&d, "docs/nota.txt").is_some());
    assert_eq!(trunk_text(&d, "src/c1.txt").as_deref(), Some("FIXED\n"));
    // Exactly one repair of that change entered.
    let repairs = d.ok("log", json!({"project": "demo", "limit": 100}))["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["agent"] == "jig-repair")
        .count();
    assert_eq!(repairs, 1);
}

#[test]
fn a_repair_the_verifier_reverts_again_is_not_repaired_again() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(scratch.path(), &repair_table("fake-repair-poison.sh", ""));
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "the repair enters", finished);
    assert_eq!(j["status"], "entered", "{j}");
    let m = j["tx"].as_u64().unwrap();
    // The server accepted it (the failing test passes) but the whole battery does not: the verifier reverts it.
    let reverted = {
        d.ok("verify_now", json!({"project": "demo"}));
        let mut r = 0;
        assert!(wait_until(LONG, || {
            r = status(&d)["reverts"]
                .as_array()
                .and_then(|v| v.iter().find(|v| v["tx"] == m))
                .and_then(|v| v["revert_tx"].as_u64())
                .unwrap_or(0);
            r != 0
        }));
        r
    };
    let after = wait_job(&d, n, "noted", |j| !j["reverted_again"].is_null());
    assert_eq!(after["reverted_again"]["tx"], m);
    assert_eq!(after["reverted_again"]["revert_tx"], reverted);
    assert!(
        after["line"]
            .as_str()
            .unwrap()
            .contains("no se reintenta sola")
    );
    // No second repair, of the repair or of anything: the verifier is quiet and the trunk stays as it is.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(status(&d)["repairs"].as_array().unwrap().len(), 1);
    assert_eq!(d.tip("demo"), reverted);
    let who: Vec<String> = d.ok("log", json!({"project": "demo", "limit": 100}))["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["agent"].as_str().map(str::to_string))
        .filter(|a| a == "jig-repair")
        .collect();
    assert_eq!(who.len(), 1);
}

#[test]
fn the_notice_of_a_reverted_change_says_a_repair_is_coming() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &format!(
            "[repair]\nenabled = true\ncommand = \"sh {}/fake-repair-delayed.sh 4\"\ntimeout_s = 120\n",
            resolvers().display()
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let (folder, path) = d.start("demo", "poner c1", "a1");
    write(&path, "src/c1.txt", "BREAK\n");
    write(
        &path,
        "tests/c1_test.sh",
        "# checks\nif grep -q BREAK src/c1.txt; then exit 1; fi\n",
    );
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "agrega c1"}),
    );
    let n = landed["tx"].as_u64().unwrap();
    verify_until_reverted(&d, n);
    let notice = d.ok("status", json!({"folder": folder, "agent": "a1"}));
    let reverted = &notice["reverted"][0];
    assert_eq!(reverted["tx"], n, "{notice}");
    assert!(
        reverted["repair"]["line"]
            .as_str()
            .unwrap()
            .contains("reparación"),
        "{reverted}"
    );
    wait_job(&d, n, "ends", finished);
    // The folder the author keeps is untouched by the repairer.
    assert_eq!(read(&path, "src/c1.txt"), "BREAK\n");
}

#[test]
fn the_repairer_gets_everything_it_needs_in_its_package() {
    let scratch = tempfile::tempdir().unwrap();
    let keep = tempfile::tempdir().unwrap();
    let k = keep.path().display();
    write(
        keep.path(),
        "script.sh",
        &format!(
            "set -e\ncp -R .jig/repair {k}/repair\ncp src/c1.txt {k}/c1.txt\ncp tests/c1_test.sh {k}/test.sh\nenv | grep '^JIG_' | sort > {k}/env.txt\nprintf '{{\"verdict\": \"no puedo\", \"explanation\": \"solo miraba\"}}' > .jig/repair/verdict.json\n"
        ),
    );
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &format!(
            "[repair]\nenabled = true\ncommand = \"sh {k}/script.sh\"\nsandbox_write = [\"{k}\"]\ntimeout_s = 60\nkeep_failed = false\n"
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let (folder, path) = d.start("demo", "tarea del autor", "a1");
    write(&path, "src/c1.txt", "BREAK\n");
    write(
        &path,
        "tests/c1_test.sh",
        "# checks\nif grep -q BREAK src/c1.txt; then exit 1; fi\n",
    );
    let n = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "agrega c1"}),
    )["tx"]
        .as_u64()
        .unwrap();
    let revert = verify_until_reverted(&d, n);
    wait_job(&d, n, "ends", finished);
    // The tree is the trunk with the change laid over it, BREAK and all.
    assert_eq!(read(keep.path(), "c1.txt"), "BREAK\n");
    let pkg: Value = serde_json::from_str(&read(keep.path(), "repair/repair.json")).unwrap();
    assert_eq!(pkg["schema"], 1);
    assert_eq!(pkg["change"]["tx"], n);
    assert_eq!(pkg["change"]["agent"], "a1");
    assert_eq!(pkg["change"]["task"], "tarea del autor");
    assert_eq!(pkg["change"]["motive"], "agrega c1");
    assert_eq!(pkg["revert_tx"], revert);
    assert_eq!(
        pkg["change"]["paths"],
        json!(["src/c1.txt", "tests/c1_test.sh"])
    );
    assert_eq!(pkg["failure"]["tests"][0]["name"], "c1::checks");
    assert_eq!(
        pkg["failure"]["tests"][0]["locations"][0]["file"],
        "tests/c1_test.sh"
    );
    assert_eq!(pkg["commands"]["rerun"], "sh tests.sh c1::checks");
    assert_eq!(pkg["commands"]["rerun_scope"], "narrow");
    assert_eq!(pkg["commands"]["check"], "true");
    assert_eq!(pkg["protected_tests"], json!(["tests/c1_test.sh"]));
    assert_eq!(pkg["allow_test_changes"], false);
    let md = read(keep.path(), "repair/REPARAR.md");
    assert!(md.contains("sh tests.sh c1::checks") && md.contains("agrega c1"));
    assert!(md.contains("No borres, no saltes"));
    let diff = read(keep.path(), "repair/change.diff");
    assert!(diff.contains("+++ b/src/c1.txt") && diff.contains("+BREAK"));
    assert!(read(keep.path(), "repair/failure.txt").contains("c1::checks"));
    // The environment: the repairer's variables, and nothing of the server's.
    let env = read(keep.path(), "env.txt");
    for var in [
        "JIG_REPAIR=1",
        "JIG_REPAIR_ATTEMPT=1",
        "JIG_REPAIR_MAX_ATTEMPTS=1",
        &format!("JIG_REPAIR_OF={n}"),
        &format!("JIG_REPAIR_REVERT={revert}"),
        "JIG_REPAIR_RERUN=sh tests.sh c1::checks",
        "JIG_VERDICT_FILE=",
        "JIG_REPAIR_DIR=",
    ] {
        assert!(env.contains(var), "{var} missing in\n{env}");
    }
    assert!(
        !env.contains("JIG_HOME"),
        "the repairer never learns where the server lives"
    );
    assert!(!env.contains("hunter2"));
}

#[test]
fn the_tests_the_change_affects_are_repeated_before_it_enters() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    // The repairer fixes the failing test but brings a second one that fails: only `affected` sees it.
    let p = project(
        scratch.path(),
        &format!("{}\n", repair_table("fake-repair-poison.sh", "")),
    );
    // `affected` lives in [verify]: rewrite the project's jig.toml with it (always full runs for the verifier).
    let toml = std::fs::read_to_string(p.path().join("jig.toml")).unwrap().replace(
        "[verify]\n",
        "[verify]\nfull_every = 1\naffected = \"echo c1::checks poison::checks\"\nrun_affected = \"sh tests.sh {}\"\n",
    );
    write(p.path(), "jig.toml", &toml);
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "affected refuses", finished);
    assert_eq!(j["status"], "failed", "{j}");
    assert_eq!(j["reason"], "affected_failed", "{j}");
    let names: Vec<&str> = j["attempts"][0]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["check", "rerun", "affected"]);
    assert_eq!(d.tip("demo"), revert);
}

#[test]
fn a_whole_project_selection_leaves_the_full_battery_to_the_verifier() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(scratch.path(), &repair_table("fake-repair-good.sh", ""));
    let toml = std::fs::read_to_string(p.path().join("jig.toml"))
        .unwrap()
        .replace(
            "[verify]\n",
            "[verify]\nfull_every = 1\naffected = \"echo ALL\"\n",
        );
    write(p.path(), "jig.toml", &toml);
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "enters", finished);
    assert_eq!(j["status"], "entered", "{j}");
    let card = record(&d, j["tx"].as_u64().unwrap());
    let checks = card["server_saw"]["repair"]["checks"].as_array().unwrap();
    let affected = checks.iter().find(|c| c["name"] == "affected").unwrap();
    assert_eq!(affected["skipped"], true);
    assert!(
        affected["note"]
            .as_str()
            .unwrap()
            .contains("batería completa"),
        "{affected}"
    );
}

#[test]
fn a_server_that_dies_mid_repair_leaves_a_failed_job_nothing_running_and_no_retry() {
    let scratch = tempfile::tempdir().unwrap();
    let mut d = Daemon::launch();
    let p = project(
        scratch.path(),
        &format!(
            "[repair]\nenabled = true\ncommand = \"sh {}/fake-repair-delayed.sh 31\"\ntimeout_s = 120\n",
            resolvers().display()
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    wait_job(&d, n, "running", |j| j["status"] == "running");
    d.crash_and_restart();
    let j = wait_job(&d, n, "interrupted", finished);
    assert_eq!(j["status"], "failed", "{j}");
    assert_eq!(j["reason"], "interrupted");
    assert!(j["line"].as_str().unwrap().contains("jig reapply"));
    // Nothing started again by itself, nothing left behind.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(d.tip("demo"), revert);
    assert!(!leftover_packages(&d));
    let pgrep = std::process::Command::new("pgrep")
        .args(["-f", "fake-repair-delayed.sh 31"])
        .output()
        .unwrap();
    assert!(pgrep.stdout.is_empty(), "the repairer died with the server");
}

#[test]
fn a_report_written_before_f11_is_read_again_from_its_output() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = project(
        scratch.path(),
        &format!(
            "[resolver]\nenabled = false\n{}\n",
            cmd("fake-repair-good.sh")
        ),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    // An old server wrote reports without the structured failure.
    let path = d
        .home
        .path()
        .join("projects/demo/verify/reports")
        .join(format!("{n}.json"));
    let mut report: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(
        report["failure"]["tests"][0]["name"] == "c1::checks",
        "{report}"
    );
    report.as_object_mut().unwrap().remove("failure");
    std::fs::write(&path, serde_json::to_vec(&report).unwrap()).unwrap();
    d.ok("repair", json!({"project": "demo", "tx": n, "once": true}));
    let j = wait_job(&d, n, "enters", finished);
    assert_eq!(j["status"], "entered", "{j}");
    let card = record(&d, j["tx"].as_u64().unwrap());
    assert_eq!(card["server_saw"]["repair"]["rerun"]["scope"], "narrow");
}

// ---- F12.1: the acceptance understands `@dependents`; `--recheck` checks a kept result again ----

/// The selection runner of the projects below: logs `<kind> <selectors>` and the selection variables, and
/// refuses a selector that is an `@` word (what a project script that does not know `@dependents` does).
const RUN_SELECTION: &str = r#"kind="$1"; shift
echo "$kind $* | touched=[$JIG_TOUCHED] dependents=[$JIG_DEPENDENTS] repeat=$JIG_REPEAT_TOUCHED" >> "$SEL_LOG"
for a in "$@"; do
  case "$a" in @*) echo "selector desconocido: $a"; exit 3 ;; esac
done
[ -f "$GATE_FILE" ] || { echo "ENTORNO CAIDO: falta $GATE_FILE"; exit 1; }
exec sh tests.sh "$@"
"#;

/// `jig.toml` of a project whose `affected` prints `@dependents`, with the selection runner above.
fn dependents_project(scratch: &Path, repair: &str) -> tempfile::TempDir {
    let log = scratch.join("sel.log");
    let gate = scratch.join("up");
    let p = project(scratch, repair);
    let runner = RUN_SELECTION
        .replace("$SEL_LOG", &log.display().to_string())
        .replace("$GATE_FILE", &gate.display().to_string());
    write(p.path(), "runsel.sh", &runner);
    let toml = std::fs::read_to_string(p.path().join("jig.toml"))
        .unwrap()
        .replace(
            "[verify]\n",
            "[verify]\nfull_every = 1\naffected = \"echo c1::checks @dependents dep::checks\"\nrun_affected = \"sh runsel.sh dep {}\"\nrun_touched = \"sh runsel.sh touched {}\"\nrepeat_touched = 2\n",
        );
    write(p.path(), "jig.toml", &toml);
    p
}

/// A repairer that counts its runs in `scratch/model-runs` and then does what `fake-repair-good.sh` does.
fn counting_repairer(scratch: &Path) -> String {
    write(
        scratch,
        "wrapper.sh",
        &format!(
            "echo run >> {s}/model-runs\nexec sh {r}/fake-repair-good.sh\n",
            s = scratch.display(),
            r = resolvers().display()
        ),
    );
    format!(
        "[repair]\nenabled = true\ncommand = \"sh {s}/wrapper.sh\"\nsandbox_write = [\"{s}\"]\ntimeout_s = 120\nkeep_failed = true\n",
        s = scratch.display()
    )
}

fn model_runs(scratch: &Path) -> usize {
    std::fs::read_to_string(scratch.join("model-runs")).map_or(0, |t| t.lines().count())
}

#[test]
fn an_affected_that_prints_dependents_is_split_before_the_repair_is_accepted() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = dependents_project(scratch.path(), &repair_table("fake-repair-good.sh", ""));
    std::fs::write(scratch.path().join("up"), "").unwrap();
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "enters", finished);
    assert_eq!(j["status"], "entered", "{j}");
    let card = record(&d, j["tx"].as_u64().unwrap());
    let checks = card["server_saw"]["repair"]["checks"].as_array().unwrap();
    let affected = checks.iter().find(|c| c["name"] == "affected").unwrap();
    assert_eq!(affected["ok"], true, "{affected}");
    assert_eq!(affected["skipped"], false, "{affected}");
    // What touched went through run_touched (repeated, {repeat}), the dependents through run_affected, and
    // both saw the selection variables the verifier gives its commands.
    let log = std::fs::read_to_string(scratch.path().join("sel.log")).unwrap();
    assert!(
        log.contains("dep dep::checks | touched=[c1::checks] dependents=[dep::checks] repeat=2"),
        "{log}"
    );
    assert!(
        log.contains("touched c1::checks | touched=[c1::checks]"),
        "{log}"
    );
    assert!(!log.contains('@'), "{log}");
}

#[test]
fn a_failed_affected_says_the_command_that_ran_and_the_end_of_its_output() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    // The gate file does not exist: the project's selection runner fails the way a down environment does.
    let p = dependents_project(scratch.path(), &counting_repairer(scratch.path()));
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "affected refuses", finished);
    assert_eq!(j["status"], "failed", "{j}");
    assert_eq!(j["reason"], "affected_failed", "{j}");
    let line = j["line"].as_str().unwrap();
    assert!(
        line.contains("sh runsel.sh"),
        "the command is in the line: {line}"
    );
    let failed = j["attempts"][0]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["ok"] == false)
        .unwrap()
        .clone();
    assert_eq!(failed["name"], "affected");
    assert!(
        failed["command"].as_str().unwrap().contains("sh runsel.sh"),
        "{failed}"
    );
    assert!(
        failed["note"].as_str().unwrap().contains("ENTORNO CAIDO"),
        "{failed}"
    );
    assert!(
        failed["note"].as_str().unwrap().contains("código 1"),
        "{failed}"
    );
}

#[test]
fn recheck_checks_the_kept_result_again_without_calling_the_model_and_enters_it() {
    let scratch = tempfile::tempdir().unwrap();
    let mut d = Daemon::launch();
    let p = dependents_project(scratch.path(), &counting_repairer(scratch.path()));
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "affected refuses", finished);
    assert_eq!(j["reason"], "affected_failed", "{j}");
    assert_eq!(model_runs(scratch.path()), 1);
    assert!(leftover_packages(&d), "keep_failed keeps the package");
    // A restart does not take the kept result away.
    d.crash_and_restart();
    assert!(leftover_packages(&d), "the startup cleanup spares it");
    // The environment recovers; the model is not asked again.
    std::fs::write(scratch.path().join("up"), "").unwrap();
    let queued = d.ok(
        "repair",
        json!({"project": "demo", "tx": n, "recheck": true}),
    );
    assert_eq!(queued["queued"], true, "{queued}");
    assert_eq!(queued["recheck"], true, "{queued}");
    let j = wait_job(&d, n, "the recheck enters", |j| {
        finished(j) && j["attempts"].as_array().is_some_and(|a| a.len() == 2)
    });
    assert_eq!(j["status"], "entered", "{j}");
    assert_eq!(
        model_runs(scratch.path()),
        1,
        "the model script did not run again"
    );
    assert_eq!(
        j["attempts"][1]["checks"].as_array().unwrap().len(),
        3,
        "{j}"
    );
    // Entered like a normal repair: same links, same dossier block.
    let tx = j["tx"].as_u64().unwrap();
    assert!(tx > revert);
    let card = record(&d, tx);
    assert_eq!(card["agent_says"]["agent"], "jig-repair");
    assert_eq!(link_to(&card, "reapplies"), Some(n));
    assert_eq!(link_to(&card, "repairs"), Some(revert));
    assert_eq!(card["server_saw"]["repair"]["recheck_of"], 1, "{card}");
    assert_eq!(trunk_text(&d, "src/c1.txt").as_deref(), Some("FIXED\n"));
    assert!(
        !leftover_packages(&d),
        "the package goes once the result entered"
    );
    // Nothing left to check again, and it says so.
    let e = d.err(
        "repair",
        json!({"project": "demo", "tx": n, "recheck": true}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    assert_eq!(e["details"]["reason"], "already_repaired", "{e}");
}

#[test]
fn recheck_without_a_kept_package_or_with_a_trunk_that_no_longer_applies_refuses_clearly() {
    // No package: keep_failed is off.
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = dependents_project(scratch.path(), &repair_table("fake-repair-good.sh", ""));
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_job(&d, n, "affected refuses", finished);
    assert_eq!(j["reason"], "affected_failed", "{j}");
    let e = d.err(
        "repair",
        json!({"project": "demo", "tx": n, "recheck": true}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    assert_eq!(e["details"]["reason"], "no_package", "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("ya no existe"),
        "{e}"
    );
    assert_eq!(job(&d, n).unwrap()["attempts"].as_array().unwrap().len(), 1);
    // A change nobody ever tried to repair has nothing to check again.
    let scratch2 = tempfile::tempdir().unwrap();
    let d2 = Daemon::launch();
    let p2 = project(scratch2.path(), "");
    d2.import("demo", p2.path(), true);
    baseline(&d2);
    let n2 = land_broken(&d2, "a1", "c1");
    verify_until_reverted(&d2, n2);
    let e = d2.err(
        "repair",
        json!({"project": "demo", "tx": n2, "recheck": true}),
    );
    assert_eq!(e["details"]["reason"], "no_attempt", "{e}");

    // The trunk moved so that the kept result no longer applies.
    let scratch3 = tempfile::tempdir().unwrap();
    let d3 = Daemon::launch();
    let p3 = dependents_project(scratch3.path(), &counting_repairer(scratch3.path()));
    d3.import("demo", p3.path(), true);
    baseline(&d3);
    let n3 = land_broken(&d3, "a1", "c1");
    verify_until_reverted(&d3, n3);
    wait_job(&d3, n3, "affected refuses", finished);
    let (folder, path) = d3.start("demo", "otro c1", "a2");
    write(&path, "src/c1.txt", "OTRO\n");
    d3.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "c1 distinto"}),
    );
    std::fs::write(scratch3.path().join("up"), "").unwrap();
    let e = d3.err(
        "repair",
        json!({"project": "demo", "tx": n3, "recheck": true}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    assert_eq!(e["details"]["reason"], "trunk_moved", "{e}");
    assert!(e["message"].as_str().unwrap().contains("src/c1.txt"), "{e}");
    assert_eq!(model_runs(scratch3.path()), 1);
}
