//! D114: `[verify] green`, test groups with path rules, rules from before a change to them, and the
//! removed `export_requires`. Real `jigd`, real files, fake commands.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(90);

/// `verify` is the body of `[verify]` after the fixed keys; every command logs its words in `runs`.
fn config(verify: &str) -> String {
    format!(
        "[commands]\ntest = \"sh run.sh base\"\ncheck = \"sh run.sh check\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nfull_every = 1000\naffected = \"echo pkg-a\"\nrun_affected = \"sh run.sh {{}}\"\n{verify}\n"
    )
}

fn web(skip: bool) -> String {
    let rule = if skip {
        "unless_changed = [\"web/**\"]\n"
    } else {
        ""
    };
    format!("[[verify.group]]\nname = \"web\"\ncommand = \"sh run.sh web\"\n{rule}")
}

thread_local! {
    /// The log of the commands of the test running on this thread.
    static RUN_LOG: std::cell::RefCell<std::path::PathBuf> = Default::default();
}

fn logged() -> Vec<String> {
    let text = RUN_LOG.with_borrow(|p| std::fs::read_to_string(p).unwrap_or_default());
    text.lines().map(str::to_string).collect()
}

/// `land` runs `[commands] check` as its own gate: takes those lines out of what was logged since
/// `before`, so that the log is what the verifier ran.
fn forget_land_check(before: usize) {
    let mut lines = logged();
    let landed = lines.split_off(before.min(lines.len()));
    lines.extend(landed.into_iter().filter(|l| l != "run check"));
    if !lines.is_empty() {
        let text = lines.join("\n") + "\n";
        RUN_LOG.with_borrow(|p| std::fs::write(p, text).unwrap());
    } else {
        RUN_LOG.with_borrow(|p| drop(std::fs::remove_file(p)));
    }
}

fn setup(scratch: &Path, verify: &str) -> Daemon {
    setup_toml(scratch, &config(verify))
}

/// Like [`setup`], with the whole `jig.toml`.
fn setup_toml(scratch: &Path, toml: &str) -> Daemon {
    RUN_LOG.set(scratch.join("runs"));
    let script = format!(
        "echo \"run $*\" >> \"{}\"\n",
        scratch.join("runs").display()
    );
    let project = synthetic_project(&[
        ("jig.toml", toml),
        ("run.sh", &script),
        ("src/seed.txt", "ok\n"),
    ]);
    let d = Daemon::launch();
    d.import("demo", project.path(), true);
    verify_tip(&d);
    d
}

/// The lines logged since the last call.
fn runs(scratch: &Path) -> Vec<String> {
    let path = scratch.join("runs");
    let lines = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let _ = std::fs::remove_file(path);
    lines
}

fn status(d: &Daemon) -> Value {
    d.ok("verify_status", json!({"project": "demo"}))
}

fn verify_tip(d: &Daemon) -> Value {
    let tip = d.tip("demo");
    d.ok("verify_now", json!({"project": "demo"}));
    let mut last = Value::Null;
    let reached = wait_until(LONG, || {
        last = status(d);
        last["green"]["tx"] == tip && last["running"].is_null()
    });
    assert!(reached, "no green at @{tip}: {last}");
    last
}

fn land(d: &Daemon, path: &str, text: &str) -> u64 {
    let (folder, dir) = d.start("demo", "cambio", "a1");
    write(&dir, path, text);
    let before = logged().len();
    let tx = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "cambio"}),
    )["tx"]
        .as_u64()
        .unwrap();
    d.ok("release", json!({"folder": folder, "agent": "a1"}));
    forget_land_check(before);
    tx
}

#[test]
fn affected_green_says_its_kind_and_lists_what_it_skipped() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(
        scratch.path(),
        &format!("green = \"affected\"\n{}", web(true)),
    );
    assert_eq!(
        runs(scratch.path()),
        ["run base", "run web"],
        "with no green everything runs"
    );
    land(&d, "src/b.txt", "b\n");
    let s = verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run pkg-a"]);
    assert_eq!(
        s["green"]["kind"], "verde por lo tocado: 1 paquete; saltado: web",
        "{s}"
    );
    let not_run = s["green"]["not_run"].to_string();
    assert!(
        not_run.contains("grupo web") && not_run.contains("el resto de la batería"),
        "{not_run}"
    );
    let tip = land(&d, "web/x.js", "x\n");
    verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run pkg-a", "run web"]);
    let dest = scratch.path().join("out");
    let out = d.ok(
        "export",
        json!({"project": "demo", "green": true, "dest": dest}),
    );
    assert_eq!(
        (out["tx"].as_u64(), out["level"].as_str()),
        (Some(tip), Some("affected")),
        "{out}"
    );
}

/// A person accepts that the rules of `@tx` replace the ones in force.
fn accept(d: &Daemon, tx: u64) -> Value {
    let args = json!({"project": "demo", "tx": tx, "reason": "lo decide el dueño"});
    d.ok("verify_accept_rules", args)
}

#[test]
fn lowering_green_waits_for_a_person_also_after_a_green() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"full\"");
    runs(scratch.path());
    let full = status(&d)["green_full"]["tx"].clone();
    let lowered = land(&d, "jig.toml", &config("green = \"check\""));
    let s = verify_tip(&d);
    // Still `full`, and pending: it does not force the battery, the selection runs.
    assert_eq!(runs(scratch.path()), ["run pkg-a"]);
    assert_eq!(s["green"]["previous_rules"], true, "{s}");
    assert_eq!(s["green_rule"], "full", "{s}");
    assert_eq!(s["rules_pending"], true, "{s}");
    land(&d, "src/b.txt", "b\n");
    verify_tip(&d);
    assert_eq!(
        runs(scratch.path()),
        ["run pkg-a"],
        "the green changed nothing"
    );
    accept(&d, lowered);
    land(&d, "src/c.txt", "c\n");
    let s = verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run check"]);
    assert_eq!(
        s["green"]["kind"], "verde por compilar (no corrió ninguna prueba)",
        "{s}"
    );
    assert_eq!(s["green_full"]["tx"], full, "{s}");
}

#[test]
fn a_new_skip_rule_waits_for_a_person() {
    let scratch = tempfile::tempdir().unwrap();
    let before = format!("green = \"affected\"\n{}", web(false));
    let d = setup(scratch.path(), &before);
    runs(scratch.path());
    let skip = land(
        &d,
        "jig.toml",
        &config(&format!("green = \"affected\"\n{}", web(true))),
    );
    let s = verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run pkg-a", "run web"]);
    assert_eq!(s["green"]["previous_rules"], true, "{s}");
    land(&d, "src/b.txt", "b\n");
    verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run pkg-a", "run web"]);
    accept(&d, skip);
    land(&d, "src/c.txt", "c\n");
    verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run pkg-a"]);
}

#[test]
fn loosening_the_verifier_after_a_green_still_needs_a_person() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"full\"");
    let loose = land(
        &d,
        "jig.toml",
        &config("green = \"full\"\nauto_revert = false\ntimeout_s = 30"),
    );
    verify_tip(&d);
    land(&d, "src/b.txt", "b\n");
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
    let args = json!({"project": "demo", "tx": loose, "reason": "r"});
    let mut preview = args.clone();
    preview["preview"] = json!(true);
    let waived = d.ok("verify_accept_rules", preview)["waived"].to_string();
    assert!(
        waived.contains("auto_revert") && waived.contains("timeout_s"),
        "{waived}"
    );
    let mut as_agent = args.clone();
    as_agent["agent"] = json!("a1");
    assert_eq!(d.err("verify_accept_rules", as_agent)["code"], "Forbidden");
    d.ok("verify_accept_rules", args);
    assert_eq!(status(&d)["rules_pending"], false);
}

#[test]
fn tightening_applies_without_anybody() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"affected\"\nauto_revert = false");
    land(&d, "jig.toml", &config("green = \"full\""));
    let s = verify_tip(&d);
    assert_eq!(s["green_rule"], "full", "{s}");
    assert_eq!(s["rules_pending"], false, "{s}");
    // The reversion it switched on is in force: switching it off again waits.
    land(
        &d,
        "jig.toml",
        &config("green = \"full\"\nauto_revert = false"),
    );
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
}

#[test]
fn a_changed_command_stays_pending_after_a_green() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"full\"");
    let toml = config("green = \"full\"").replace("sh run.sh base", "true");
    let changed = land(&d, "jig.toml", &toml);
    verify_tip(&d);
    land(&d, "src/b.txt", "b\n");
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
    runs(scratch.path());
    land(&d, "src/c.txt", "c\n");
    d.ok("verify_now", json!({"project": "demo", "full": true}));
    verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run base"], "the old battery");
    accept(&d, changed);
    assert_eq!(status(&d)["rules_pending"], false);
}

#[test]
fn adding_a_missing_check_applies_without_anybody() {
    let scratch = tempfile::tempdir().unwrap();
    let toml = config("green = \"full\"");
    let without = toml.replace("check = \"sh run.sh check\"\n", "");
    let d = setup_toml(scratch.path(), &without);
    land(&d, "jig.toml", &toml);
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], false, "{s}");
}

#[test]
fn a_pending_loosening_does_not_force_full_runs() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"full\"");
    land(
        &d,
        "jig.toml",
        &config("green = \"full\"\nauto_revert = false"),
    );
    verify_tip(&d);
    runs(scratch.path());
    land(&d, "src/b.txt", "b\n");
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
    assert_eq!(runs(scratch.path()), ["run pkg-a"]);
}

#[test]
fn a_higher_full_every_waits_and_a_lower_one_applies_at_once() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"full\"");
    let often = config("green = \"full\"").replace("full_every = 1000", "full_every = 1");
    land(&d, "jig.toml", &often);
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], false, "{s}");
    runs(scratch.path());
    // Not 1000 again: that tree is the setup's, and its receipt would stand for the run.
    let higher = config("green = \"full\"").replace("full_every = 1000", "full_every = 999");
    let rarely = land(&d, "jig.toml", &higher);
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
    assert_eq!(runs(scratch.path()), ["run base"], "still every time");
    accept(&d, rarely);
    land(&d, "src/b.txt", "b\n");
    verify_tip(&d);
    assert_eq!(runs(scratch.path()), ["run pkg-a"]);
}

#[test]
fn a_higher_flaky_threshold_waits_and_a_lower_one_applies_at_once() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"full\"\nflaky_threshold = 3");
    let lower = config("green = \"full\"\nflaky_threshold = 1");
    land(&d, "jig.toml", &lower);
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], false, "{s}");
    let higher = land(
        &d,
        "jig.toml",
        &config("green = \"full\"\nflaky_threshold = 100"),
    );
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
    let args = json!({"project": "demo", "tx": higher, "reason": "r", "preview": true});
    let waived = d.ok("verify_accept_rules", args)["waived"].to_string();
    assert!(waived.contains("flaky_threshold = 1"), "{waived}");
}

#[test]
fn a_changed_or_added_selection_command_stays_pending() {
    let base = config("green = \"full\"");
    let affected = "affected = \"echo pkg-a\"\n";
    let run = "run_affected = \"sh run.sh {}\"\n";
    for (before, after, ran) in [
        (
            base.clone(),
            base.replace("echo pkg-a", "echo pkg-b"),
            "run pkg-a",
        ),
        (
            base.clone(),
            base.replace("sh run.sh {}", "sh run.sh only {}"),
            "run pkg-a",
        ),
        (
            base.replace(affected, "").replace(run, ""),
            base.clone(),
            "run base",
        ),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let d = setup_toml(scratch.path(), &before);
        land(&d, "jig.toml", &after);
        verify_tip(&d);
        runs(scratch.path());
        land(&d, "src/b.txt", "b\n");
        let s = verify_tip(&d);
        assert_eq!(s["rules_pending"], true, "{after}: {s}");
        assert_eq!(runs(scratch.path()), [ran], "{after}");
    }
}

#[test]
fn a_new_group_runs_at_once_and_its_skip_rule_waits() {
    let scratch = tempfile::tempdir().unwrap();
    let d = setup(scratch.path(), "green = \"affected\"");
    land(
        &d,
        "jig.toml",
        &config(&format!("green = \"affected\"\n{}", web(true))),
    );
    verify_tip(&d);
    runs(scratch.path());
    land(&d, "src/b.txt", "b\n");
    let s = verify_tip(&d);
    assert_eq!(s["rules_pending"], true, "{s}");
    assert_eq!(runs(scratch.path()), ["run pkg-a", "run web"]);
}

#[test]
fn an_ignored_full_every_is_said_by_health_and_by_every_green() {
    for (green, ignored) in [("affected", true), ("check", true), ("full", false)] {
        let scratch = tempfile::tempdir().unwrap();
        // `config` writes `full_every = 1000`.
        let d = setup(scratch.path(), &format!("green = \"{green}\""));
        land(&d, "src/b.txt", "b\n");
        let s = verify_tip(&d);
        let not_run = s["green"]["not_run"].to_string();
        assert_eq!(
            not_run.contains("full_every = 1000 no se aplica"),
            ignored,
            "{green}: {not_run}"
        );
        let health = d.ok("health", json!({})).to_string();
        assert_eq!(
            health.contains("full_every = 1000 no se aplica"),
            ignored,
            "{green}: {health}"
        );
    }
}

#[test]
fn removing_or_emptying_a_group_is_verified_with_the_old_group() {
    for weakened in [
        String::new(),
        "[[verify.group]]\nname = \"web\"\ncommand = \"true\"\n".to_string(),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let before = format!("green = \"affected\"\n{}", web(false));
        let d = setup(scratch.path(), &before);
        runs(scratch.path());
        land(
            &d,
            "jig.toml",
            &config(&format!("green = \"affected\"\n{weakened}")),
        );
        let changed = d.tip("demo");
        let s = verify_tip(&d);
        assert_eq!(runs(scratch.path()), ["run pkg-a", "run web"], "{weakened}");
        assert_eq!(s["green"]["previous_rules"], true, "{s}");
        land(&d, "src/b.txt", "b\n");
        verify_tip(&d);
        let still = runs(scratch.path());
        assert!(still.contains(&"run web".to_string()), "{still:?}");
        accept(&d, changed);
        land(&d, "src/c.txt", "c\n");
        verify_tip(&d);
        assert_eq!(runs(scratch.path()), ["run pkg-a"], "{weakened}");
    }
}

#[test]
fn the_removed_key_stops_only_verification_and_export() {
    let scratch = tempfile::tempdir().unwrap();
    let project = synthetic_project(&[
        ("jig.toml", &config("export_requires = \"any\"")),
        ("run.sh", "true\n"),
        ("src/seed.txt", "ok\n"),
    ]);
    let d = Daemon::launch();
    d.import("demo", project.path(), true);

    let (folder, dir) = d.start("demo", "cambio", "a1");
    d.ok("sync", json!({"folder": folder, "agent": "a1"}));
    // Even an unrelated edit of jig.toml that keeps the old key enters.
    write(
        &dir,
        "jig.toml",
        &config("export_requires = \"any\"\nmin_pause_s = 1"),
    );
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "otra cosa"}),
    );
    d.ok("release", json!({"folder": folder, "agent": "a1"}));

    let line = "green = \"affected\"";
    for (op, args) in [
        ("verify_now", json!({"project": "demo"})),
        (
            "export",
            json!({"project": "demo", "green": true, "dest": scratch.path().join("out")}),
        ),
    ] {
        let e = d.err(op, args);
        assert!(e["message"].as_str().unwrap().contains(line), "{op}: {e}");
    }
    let health = d.ok("health", json!({})).to_string();
    assert!(health.contains("export_requires"), "{health}");

    // And the change that replaces the key enters and verifies.
    land(&d, "jig.toml", &config(line));
    verify_tip(&d);
}
