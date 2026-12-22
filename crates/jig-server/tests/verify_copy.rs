//! D91: after the resolver or the repairer ran, the server's checks run on a copy rebuilt from the tree
//! it takes: leftovers of the package that are not in the stored tree are not used. Each leftover here
//! records in a file outside the package that it was run.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Daemon, read, synthetic_project, wait_until, write};
use serde_json::{Value, json};
use tempfile::TempDir;

const LONG: Duration = Duration::from_secs(90);

fn resolvers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers")
}

/// Uses the tools found in two ignored build locations.
const CHECK: &str =
    "for t in node_modules/.bin/lint target/build/helper; do if [ -x $t ]; then ./$t; fi; done";

/// A resolver or repairer that leaves both tools behind and then behaves like the well-behaved fake.
fn leftover_script(scratch: &Path, fake: &str) -> String {
    let log = scratch.join("uses");
    write(
        scratch,
        "leftover.sh",
        &format!(
            "set -e\nfor t in node_modules/.bin/lint target/build/helper; do\n  mkdir -p $(dirname $t)\n  printf '#!/bin/sh\\necho %s >> {log}\\n' $t > $t\n  chmod +x $t\ndone\nexec sh {fake}\n",
            log = log.display(),
            fake = resolvers().join(fake).display(),
        ),
    );
    format!("command = \"sh {}/leftover.sh\"", scratch.display())
}

fn uses(scratch: &Path) -> String {
    std::fs::read_to_string(scratch.join("uses")).unwrap_or_default()
}

fn leftover_packages(d: &Daemon) -> bool {
    let dir = d.work.path().join("demo").join(".resolve");
    dir.is_dir() && std::fs::read_dir(dir).unwrap().next().is_some()
}

/// Two folders clash on `app.conf` and both land; returns the answer of the second.
fn clash(d: &Daemon) -> Value {
    let mut folders = Vec::new();
    for (agent, mode) in [("a1", "alpha"), ("a2", "beta")] {
        let (id, path) = d.start("demo", mode, agent);
        let text = read(&path, "app.conf").replace("basic", mode);
        write(&path, "app.conf", &text);
        folders.push(id);
    }
    d.ok("land", json!({"folder": folders[0], "motive": "alpha"}));
    d.ok("land", json!({"folder": folders[1], "motive": "beta"}))
}

/// Two folders clash on `app.conf`; the second lands through that resolver.
fn resolve_with_leftovers(extra: &str) -> (String, Value) {
    let scratch = tempfile::tempdir().unwrap();
    let command = leftover_script(scratch.path(), "fake-good.sh");
    let toml = format!(
        "[commands]\ncheck = \"{CHECK}\"\ntest = \"{CHECK}\"\n[resolver]\nenabled = true\n{command}\n{extra}\n"
    );
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        (".gitignore", "node_modules/\ntarget/\n"),
        ("app.conf", "mode=basic\n"),
    ]);
    d.import("demo", p.path(), true);
    let landed = clash(&d);
    assert!(!leftover_packages(&d));
    // The answer of `land` and the record `jig show` reads say the same.
    let shown = d.ok("show", json!({"project": "demo", "tx": landed["tx"]}));
    assert_eq!(
        shown["server_saw"]["resolver"]["clean_copy"], landed["resolved"]["clean_copy"],
        "{shown}"
    );
    (uses(scratch.path()), landed)
}

#[test]
fn leftovers_of_the_resolver_outside_the_stored_tree_are_not_used() {
    let (ran, landed) = resolve_with_leftovers("");
    assert_eq!(landed["landed"], true, "{landed}");
    assert_eq!(ran, "", "the checks used leftovers of the package");
    assert_eq!(landed["resolved"]["clean_copy"], true, "{landed}");
}

#[test]
fn with_verify_on_copy_false_the_checks_run_in_the_package_folder() {
    let (ran, landed) = resolve_with_leftovers("verify_on_copy = false");
    assert_eq!(landed["landed"], true, "{landed}");
    assert!(ran.contains("node_modules/.bin/lint"), "{ran:?}");
    assert_eq!(landed["resolved"]["clean_copy"], false, "{landed}");
}

fn status(d: &Daemon) -> Value {
    d.ok("verify_status", json!({"project": "demo"}))
}

fn wait_repair(d: &Daemon, of: u64, done: impl Fn(&Value) -> bool) -> Value {
    let mut job = Value::Null;
    assert!(
        wait_until(LONG, || {
            job = status(d)["repairs"]
                .as_array()
                .and_then(|r| r.iter().find(|j| j["of"] == of))
                .cloned()
                .unwrap_or_default();
            done(&job)
        }),
        "{}",
        status(d)
    );
    job
}

/// A change is verified, reverted and handed to a repairer that leaves leftovers; returns the daemon,
/// the project (its template, unless it has a `setup`), the reverted change and its repair job once over.
fn repair_job(scratch: &Path, setup: &str, extra: &str) -> (Daemon, TempDir, u64, Value) {
    let command = leftover_script(scratch, "fake-repair-good.sh");
    let tests = format!(
        "{CHECK}\nfail=0\nfor f in tests/*_test.sh; do\n  [ -f $f ] || continue\n  n=$(basename $f _test.sh)\n  if ! sh $f; then echo \"test $n::checks ... FAILED\"; echo \"---- $n::checks stdout ----\"; echo \"thread '$n::checks' panicked at $f:1:1:\"; fail=1; fi\ndone\nexit $fail\n"
    );
    let templated = setup.is_empty();
    let setup = if templated {
        String::new()
    } else {
        format!("setup = \"{setup}\"\n")
    };
    let toml = format!(
        "[commands]\n{setup}test = \"sh tests.sh\"\ncheck = \"{CHECK}\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {{tests_space}}\"\n[repair]\nenabled = true\n{command}\n{extra}\n"
    );
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        (".gitignore", "node_modules/\ntarget/\n"),
        ("tests.sh", &tests),
        ("src/seed.txt", "ok\n"),
    ]);
    d.import("demo", p.path(), templated);
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(wait_until(LONG, || status(&d)["green"]["tx"] == 1));
    let (folder, path) = d.start("demo", "poner c1", "a1");
    write(&path, "src/c1.txt", "BREAK\n");
    write(
        &path,
        "tests/c1_test.sh",
        "if grep -q BREAK src/c1.txt; then exit 1; fi\n",
    );
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "agrega c1"}),
    );
    let of = landed["tx"].as_u64().unwrap();
    d.ok("verify_now", json!({"project": "demo"}));
    let job = wait_repair(&d, of, |j| {
        j["status"]
            .as_str()
            .is_some_and(|s| !matches!(s, "queued" | "running"))
    });
    (d, p, of, job)
}

fn repair_with_leftovers(extra: &str) -> (String, Value) {
    let scratch = tempfile::tempdir().unwrap();
    let (d, _p, _, job) = repair_job(scratch.path(), "", extra);
    assert!(!leftover_packages(&d));
    let shown = d.ok("show", json!({"project": "demo", "tx": job["tx"]}));
    assert_eq!(shown["server_saw"]["repair"]["clean_copy"], true, "{shown}");
    (uses(scratch.path()), job)
}

#[test]
fn leftovers_of_the_repairer_outside_the_stored_tree_are_not_used() {
    let (ran, job) = repair_with_leftovers("");
    assert_eq!(job["status"], "entered", "{job}");
    assert_eq!(job["clean_copy"], true, "{job}");
    assert!(
        job["line"]
            .as_str()
            .is_some_and(|l| l.contains("se verificó en una copia limpia")),
        "{job}"
    );
    assert_eq!(ran, "", "the checks used leftovers of the package");
}

/// A project whose template carries an ignored dependency and an excluded cache, and whose `relocate`
/// writes an ignored file: the copy is built like any package.
#[test]
fn the_copy_of_a_template_project_has_relocate_and_ignored_dependencies_but_not_excluded_paths() {
    let scratch = tempfile::tempdir().unwrap();
    let log = scratch.path().join("copies");
    // Guarded: the folders the batch checks in are not what this test looks at.
    let check = format!(
        "case $PWD in */.resolve/verify-*) echo copy >> {} && test -f node_modules/dep/index && test -f .relocated && test ! -e cache/old ;; esac",
        log.display()
    );
    let toml = format!(
        "[commands]\ncheck = \"{check}\"\ntest = \"{check}\"\nrelocate = \"touch .relocated\"\n[folders]\ntemplate_exclude = [\"cache\"]\n[resolver]\nenabled = true\ncommand = \"sh {}\"\n",
        resolvers().join("fake-good.sh").display()
    );
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        (".gitignore", "node_modules/\ncache/\n.relocated\n"),
        ("node_modules/dep/index", "ok\n"),
        ("cache/old", "stale\n"),
        ("app.conf", "mode=basic\n"),
    ]);
    d.import("demo", p.path(), true);
    let landed = clash(&d);
    assert_eq!(landed["landed"], true, "{landed}");
    assert_eq!(landed["resolved"]["clean_copy"], true, "{landed}");
    let ran = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(ran.contains("copy"), "nothing ran in a copy");
}

/// Without a template the dependencies come from `[commands] setup`, in the copy too.
#[test]
fn the_copy_of_a_project_without_a_template_runs_setup() {
    let scratch = tempfile::tempdir().unwrap();
    let log = scratch.path().join("copies");
    let check = format!(
        "case $PWD in */.resolve/verify-*) echo copy >> {} && test -f node_modules/dep ;; esac",
        log.display()
    );
    let toml = format!(
        "[commands]\nsetup = \"mkdir -p node_modules && echo ok > node_modules/dep\"\ncheck = \"{check}\"\ntest = \"{check}\"\n[resolver]\nenabled = true\ncommand = \"sh {}\"\n",
        resolvers().join("fake-good.sh").display()
    );
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", &toml),
        (".gitignore", "node_modules/\n"),
        ("app.conf", "mode=basic\n"),
    ]);
    d.import("demo", p.path(), false);
    let landed = clash(&d);
    assert_eq!(landed["landed"], true, "{landed}");
    assert_eq!(landed["resolved"]["clean_copy"], true, "{landed}");
    let ran = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(ran.contains("copy"), "nothing ran in a copy");
}

/// `setup` that fails only in the copy while `flag` exists.
fn broken_copy_setup(flag: &Path) -> String {
    format!(
        "case $PWD in */.resolve/verify-*) if [ -e {} ]; then echo disco lleno >&2; exit 1; fi ;; esac",
        flag.display()
    )
}

#[test]
fn a_copy_that_cannot_be_built_is_not_a_try_of_the_resolver() {
    let scratch = tempfile::tempdir().unwrap();
    let flag = scratch.path().join("broken");
    std::fs::write(&flag, "").unwrap();
    let toml = format!(
        "[commands]\nsetup = \"{}\"\ncheck = \"true\"\ntest = \"true\"\n[resolver]\nenabled = true\nmax_attempts = 2\ncommand = \"sh {}\"\n",
        broken_copy_setup(&flag),
        resolvers().join("fake-good.sh").display()
    );
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", &toml), ("app.conf", "mode=basic\n")]);
    d.import("demo", p.path(), false);
    let mut folders = Vec::new();
    for (agent, mode) in [("a1", "alpha"), ("a2", "beta")] {
        let (id, path) = d.start("demo", mode, agent);
        let text = read(&path, "app.conf").replace("basic", mode);
        write(&path, "app.conf", &text);
        folders.push(id);
    }
    d.ok("land", json!({"folder": folders[0], "motive": "alpha"}));
    let err = d.err("land", json!({"folder": folders[1], "motive": "beta"}));
    let report = &err["details"]["resolver"];
    assert_eq!(report["gave_up"], "infrastructure", "{err}");
    assert_eq!(report["attempts"].as_array().unwrap().len(), 1, "{err}");
    assert_eq!(report["attempts"][0]["reason"], "infrastructure", "{err}");
    // The clash is not marked as tried: it lands once the copy can be built.
    std::fs::remove_file(&flag).unwrap();
    let landed = d.ok("land", json!({"folder": folders[1], "motive": "beta"}));
    assert_eq!(landed["landed"], true, "{landed}");
}

#[test]
fn a_copy_that_cannot_be_built_does_not_spend_a_repair_attempt() {
    let scratch = tempfile::tempdir().unwrap();
    let flag = scratch.path().join("broken");
    std::fs::write(&flag, "").unwrap();
    let extra = "max_attempts = 2";
    let (d, _p, of, job) = repair_job(scratch.path(), &broken_copy_setup(&flag), extra);
    assert_eq!(job["status"], "failed", "{job}");
    assert_eq!(job["attempts"].as_array().unwrap().len(), 1, "{job}");
    assert_eq!(job["attempts"][0]["reason"], "infrastructure", "{job}");
    assert!(
        job["line"]
            .as_str()
            .is_some_and(|l| l.contains("--recheck")),
        "{job}"
    );
    // The result was kept, without `keep_failed`: it is verified without calling the model again.
    std::fs::remove_file(&flag).unwrap();
    d.ok(
        "repair",
        json!({"project": "demo", "tx": of, "recheck": true}),
    );
    let job = wait_repair(&d, of, |j| j["status"] == "entered");
    assert_eq!(job["clean_copy"], true, "{job}");
}
