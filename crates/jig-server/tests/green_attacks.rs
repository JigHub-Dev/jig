//! D114: the ways a change to `jig.toml`, a test group or an earlier green could give a green that
//! proves less than it says. Real `jigd`, real files, fake commands.
mod common;

use std::path::Path;
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(90);

fn config(verify: &str) -> String {
    format!(
        "[commands]\ntest = \"sh run.sh base\"\ncheck = \"sh run.sh check\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nfull_every = 1000\nauto_revert = false\naffected = \"echo pkg-a\"\nrun_affected = \"sh run.sh {{}}\"\n{verify}\n"
    )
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

/// The battery (and any selection) fails while src/break exists; `check` never does.
fn setup(scratch: &Path, verify: &str, extra: &[(&str, &str)]) -> Daemon {
    RUN_LOG.set(scratch.join("runs"));
    let script = format!(
        "echo \"run $*\" >> \"{}\"\nif [ \"$1\" != check ] && [ -e src/break ]; then echo failed; exit 1; fi\n",
        scratch.join("runs").display()
    );
    let toml = config(verify);
    let mut files = vec![
        ("jig.toml", toml.as_str()),
        ("run.sh", script.as_str()),
        ("src/seed.txt", "ok\n"),
    ];
    files.extend_from_slice(extra);
    let project = synthetic_project(&files);
    let d = Daemon::launch();
    d.import("demo", project.path(), true);
    d
}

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

fn round(d: &Daemon) -> Value {
    let before = status(d)["rounds"].as_u64().unwrap_or(0);
    d.ok("verify_now", json!({"project": "demo"}));
    let mut last = Value::Null;
    assert!(
        wait_until(LONG, || {
            last = status(d);
            last["rounds"].as_u64().unwrap_or(0) > before && last["running"].is_null()
        }),
        "no round: {last}"
    );
    last
}

fn full(d: &Daemon) -> Value {
    let before = status(d)["rounds"].as_u64().unwrap_or(0);
    d.ok("verify_now", json!({"project": "demo", "full": true}));
    let mut last = Value::Null;
    assert!(
        wait_until(LONG, || {
            last = status(d);
            last["rounds"].as_u64().unwrap_or(0) > before && last["running"].is_null()
        }),
        "no round: {last}"
    );
    last
}

fn land_all(d: &Daemon, files: &[(&str, &str)]) -> u64 {
    let (folder, dir) = d.start("demo", "cambio", "a1");
    for (p, t) in files {
        write(&dir, p, t);
    }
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
fn a_group_command_cannot_reach_into_the_shell_of_the_battery() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"full\"", &[]);
    round(&d);
    runs(s_.path());
    let tip = land_all(
        &d,
        &[
            (
                "jig.toml",
                &config(
                    "green = \"full\"\n[[verify.group]]\nname = \"extra\"\ncommand = \"true) || (true\"\n",
                ),
            ),
            ("src/break", "x\n"),
        ],
    );
    let s = round(&d);
    assert_ne!(s["green"]["tx"], tip, "{s}");
    let s = full(&d);
    assert_ne!(s["green_full"]["tx"], tip, "{s}");
}

#[test]
fn dropping_the_battery_while_lowering_green_gives_no_green() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"full\"", &[]);
    round(&d);
    runs(s_.path());
    let weak = config("green = \"check\"").replace("test = \"sh run.sh base\"\n", "");
    let tip = land_all(&d, &[("jig.toml", &weak), ("src/break", "x\n")]);
    let s = round(&d);
    assert!(runs(s_.path()).contains(&"run pkg-a".to_string()));
    assert_ne!(s["green"]["tx"], tip, "{s}");
    let s = full(&d);
    assert!(runs(s_.path()).contains(&"run base".to_string()));
    assert_ne!(s["green"]["tx"], tip, "{s}");
    assert!(
        s["blocked"]["why"]
            .as_str()
            .is_some_and(|w| w.contains("--accept-rules @")),
        "{s}"
    );
}

#[test]
fn a_green_that_repeats_a_compile_only_green_ran_no_test() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"check\"", &[]);
    round(&d);
    land_all(&d, &[("src/break", "x\n")]);
    round(&d);
    land_all(&d, &[("src/seed.txt", "tmp\n")]);
    land_all(&d, &[("src/seed.txt", "ok\n")]);
    let s = round(&d);
    assert_eq!(s["green"]["scope"], "unchanged", "{s}");
    let tip = land_all(&d, &[("jig.toml", &config("green = \"affected\""))]);
    runs(s_.path());
    d.err(
        "export",
        json!({"project": "demo", "green": true, "dest": s_.path().join("out")}),
    );
    // And the next verification has no tested base: everything runs, and fails.
    let s = round(&d);
    assert!(runs(s_.path()).contains(&"run base".to_string()));
    assert_ne!(s["green"]["tx"], tip, "{s}");
}

#[test]
fn a_project_with_no_green_yet_cannot_weaken_its_own_rules() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"full\"", &[("src/break", "x\n")]);
    let s = round(&d);
    assert!(s["green"].is_null(), "{s}");
    runs(s_.path());
    land_all(&d, &[("jig.toml", &config("green = \"check\""))]);
    let s = round(&d);
    assert!(runs(s_.path()).contains(&"run base".to_string()));
    assert!(s["green"].is_null(), "{s}");
}

#[test]
fn a_bare_directory_in_unless_changed_means_what_is_under_it() {
    let s_ = tempfile::tempdir().unwrap();
    let group = "green = \"full\"\n[[verify.group]]\nname = \"web\"\ncommand = \"sh run.sh web\"\nunless_changed = [\"Web\"]\n";
    let d = setup(s_.path(), group, &[("web/a.js", "a\n")]);
    round(&d);
    runs(s_.path());
    land_all(&d, &[("web/a.js", "changed\n")]);
    round(&d);
    assert!(runs(s_.path()).contains(&"run web".to_string()));
}

#[test]
fn a_change_of_command_is_verified_with_the_previous_one() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"full\"", &[]);
    round(&d);
    runs(s_.path());
    let weak = config("green = \"full\"\ncommand = \"true\"");
    let tip = land_all(&d, &[("jig.toml", &weak), ("src/break", "x\n")]);
    let s = full(&d);
    assert!(runs(s_.path()).contains(&"run base".to_string()));
    assert_ne!(s["green_full"]["tx"], tip, "{s}");
}

#[test]
fn a_broken_old_command_blocks_its_fix_until_a_person_accepts() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"full\"", &[]);
    round(&d);
    let fixed = config("green = \"full\"").replace("sh run.sh base", "sh run.sh new");
    // The old command stops working with the same change that replaces it.
    let script = format!(
        "echo \"run $*\" >> \"{}\"\nif [ \"$1\" = base ]; then echo gone; exit 1; fi\n",
        s_.path().join("runs").display()
    );
    runs(s_.path());
    let tip = land_all(&d, &[("jig.toml", &fixed), ("run.sh", &script)]);
    round(&d);
    assert!(runs(s_.path()).contains(&"run pkg-a".to_string()));
    let s = full(&d);
    assert_ne!(s["green_full"]["tx"], tip, "{s}");
    let why = s["blocked"]["why"].as_str().unwrap_or_default();
    assert!(
        why.contains(&format!("jig verify --accept-rules @{tip} --reason")),
        "{s}"
    );
    let args = json!({"project": "demo", "tx": tip, "reason": "el script viejo ya no existe"});
    let mut as_agent = args.clone();
    as_agent["agent"] = json!("a1");
    let e = d.err("verify_accept_rules", as_agent);
    assert_eq!(e["code"], "Forbidden", "{e}");
    let accepted = d.ok("verify_accept_rules", args.clone());
    assert_eq!(accepted["human_verified"], false, "{accepted}");
    let health = d.ok("health", json!({}));
    assert!(
        health.to_string().contains("sin persona verificada"),
        "{health}"
    );
    assert!(
        accepted["waived"].to_string().contains("sh run.sh base"),
        "{accepted}"
    );
    // Nothing left to waive.
    d.err("verify_accept_rules", args);
    runs(s_.path());
    // Under the accepted rules `affected` picks again: ask for the battery itself.
    let s = full(&d);
    assert_eq!(s["green"]["tx"], tip, "{s}");
    assert_eq!(runs(s_.path()), ["run new"]);
    assert!(s["blocked"].is_null(), "{s}");
}

#[test]
fn a_removed_group_that_had_a_skip_rule_still_runs_once() {
    let s_ = tempfile::tempdir().unwrap();
    let group = "green = \"affected\"\n[[verify.group]]\nname = \"web\"\ncommand = \"sh run.sh web\"\nunless_changed = [\"web/**\"]\n";
    let d = setup(s_.path(), group, &[("web/a.js", "a\n")]);
    round(&d);
    runs(s_.path());
    land_all(&d, &[("jig.toml", &config("green = \"affected\""))]);
    round(&d);
    assert_eq!(runs(s_.path()), ["run pkg-a", "run web"]);
}

#[test]
fn a_stricter_rule_taken_back_before_being_met_is_still_asked() {
    let s_ = tempfile::tempdir().unwrap();
    let d = setup(s_.path(), "green = \"affected\"", &[]);
    round(&d);
    runs(s_.path());
    land_all(&d, &[("jig.toml", &config("green = \"full\""))]);
    // A file too: the same tree as `@1` would be covered by the run it already had.
    let tip = land_all(
        &d,
        &[
            ("jig.toml", &config("green = \"affected\"")),
            ("src/b.txt", "b\n"),
        ],
    );
    assert_eq!(status(&d)["green_rule"], "full");
    // Pending, it does not force the battery: the next full run meets it.
    round(&d);
    assert_eq!(runs(s_.path()), ["run pkg-a"]);
    assert_eq!(status(&d)["green_rule"], "full");
    let s = full(&d);
    assert_eq!(runs(s_.path()), ["run base"]);
    assert_eq!(s["green"]["tx"], tip, "{s}");
    // Met, it is in force: going back is a person's decision.
    assert_eq!(s["green_rule"], "full", "{s}");
    let args = json!({"project": "demo", "tx": tip, "reason": "lo decide el dueño"});
    d.ok("verify_accept_rules", args);
    assert_eq!(status(&d)["green_rule"], "affected");
}

#[test]
fn a_removed_key_is_said_once_by_the_background_verifier() {
    let s_ = tempfile::tempdir().unwrap();
    let toml = config("green = \"full\"\nexport_requires = \"any\"")
        .replace("mode = \"manual\"", "mode = \"continuous\"");
    let project = synthetic_project(&[("jig.toml", &toml), ("run.sh", "true\n")]);
    let d = Daemon::launch();
    d.import("demo", project.path(), true);
    let mut last = Value::Null;
    assert!(
        wait_until(LONG, || {
            last = status(&d);
            !last["blocked"].is_null()
        }),
        "{last}"
    );
    std::thread::sleep(Duration::from_millis(600));
    let s = status(&d);
    assert!(s["rounds"].as_u64().unwrap_or(0) <= 2, "{s}");
    assert!(
        s["blocked"]["why"]
            .as_str()
            .is_some_and(|w| w.contains("export_requires")),
        "{s}"
    );
    assert!(runs(s_.path()).is_empty());
}

/// Like [`setup`], with a verifier that reverts.
fn reverting(scratch: &Path, verify: &str) -> Daemon {
    let d = setup(scratch, verify, &[]);
    round(&d);
    let on = config(verify).replace("auto_revert = false", "auto_revert = true");
    land_all(&d, &[("jig.toml", &on)]);
    round(&d);
    runs(scratch);
    d
}

fn on(verify: &str) -> String {
    config(verify).replace("auto_revert = false", "auto_revert = true")
}

/// `@tip` was undone and the trunk can be green again.
fn assert_recovers_from(d: &Daemon, tip: u64) {
    assert!(
        wait_until(LONG, || d.tip("demo") > tip),
        "not reverted: {}",
        status(d)
    );
    let s = round(d);
    assert_eq!(s["green"]["tx"], tip + 1, "{s}");
    assert!(s["blocked"].is_null(), "{s}");
}

#[test]
fn breaking_code_with_a_command_edit_is_reverted() {
    let s_ = tempfile::tempdir().unwrap();
    let d = reverting(s_.path(), "green = \"full\"");
    let edit = on("green = \"full\"\ncommand = \"true\"");
    let tip = land_all(&d, &[("jig.toml", &edit), ("src/break", "x\n")]);
    round(&d);
    assert!(runs(s_.path()).contains(&"run pkg-a".to_string()));
    full(&d);
    assert!(runs(s_.path()).contains(&"run base".to_string()));
    assert_recovers_from(&d, tip);
}

#[test]
fn a_break_that_enters_after_a_command_edit_is_reverted() {
    let s_ = tempfile::tempdir().unwrap();
    let d = reverting(s_.path(), "green = \"full\"");
    let edit = on("green = \"full\"\ncommand = \"sh run.sh other\"");
    land_all(&d, &[("jig.toml", &edit)]);
    // Not verified in between: the rules of before the edit still judge the break.
    let tip = land_all(&d, &[("src/break", "x\n")]);
    round(&d);
    assert_recovers_from(&d, tip);
}

#[test]
fn a_new_group_that_fails_on_every_tree_is_not_reverted() {
    let s_ = tempfile::tempdir().unwrap();
    let d = reverting(s_.path(), "green = \"full\"");
    let group = on("green = \"full\"\n[[verify.group]]\nname = \"bad\"\ncommand = \"false\"");
    let tip = land_all(&d, &[("jig.toml", &group), ("src/more.txt", "x\n")]);
    // Known limit: it fails on the last green too, so it reads as the environment's fault. Nothing
    // is reverted and `@verde` stays behind until somebody mends the group.
    let s = round(&d);
    assert_eq!(d.tip("demo"), tip, "{s}");
    assert_ne!(s["green"]["tx"], tip, "{s}");
}

#[test]
fn a_breaking_change_cannot_switch_off_its_own_round() {
    let s_ = tempfile::tempdir().unwrap();
    let d = reverting(s_.path(), "green = \"full\"");
    let off =
        config("green = \"full\"\ntimeout_s = 1").replace("enabled = true", "enabled = false");
    let tip = land_all(&d, &[("jig.toml", &off), ("src/break", "x\n")]);
    round(&d);
    assert!(runs(s_.path()).contains(&"run pkg-a".to_string()));
    full(&d);
    assert!(runs(s_.path()).contains(&"run base".to_string()));
    assert_recovers_from(&d, tip);
}

#[test]
fn a_receipt_of_the_full_run_with_groups_is_accepted() {
    let s_ = tempfile::tempdir().unwrap();
    let group =
        "green = \"affected\"\n[[verify.group]]\nname = \"web\"\ncommand = \"sh run.sh web\"";
    let d = setup(s_.path(), group, &[]);
    // The release run of this tree.
    full(&d);
    assert_eq!(runs(s_.path()), ["run base", "run web"]);
    land_all(&d, &[("src/seed.txt", "other\n")]);
    round(&d);
    let tip = land_all(&d, &[("src/seed.txt", "ok\n")]);
    runs(s_.path());
    let s = round(&d);
    assert_eq!(s["green"]["scope"], "receipt", "{s}");
    assert_eq!(s["green_full"]["tx"], tip, "{s}");
    assert!(runs(s_.path()).is_empty());
}
