//! F12: defects of the first real run of verifier -> reversion -> repairer (docs/F12-CONTRATO.md).
//! Real `jigd`, real files, fake commands: no model and no network.

mod common;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(90);
#[cfg(unix)]
const TOKEN: &str = "sk-ant-oat01-FAKE0123456789";

fn resolvers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers")
}

/// The battery `tests.sh` runs every `tests/*_test.sh` (as `<name>::checks`), or only the names it is given;
/// it passes everything while the file `lucky` exists. Every run is logged in `runs`.
fn project(scratch: &Path, extra: &str) -> tempfile::TempDir {
    project_with(scratch, extra, true)
}

/// `rerun`: whether the project can run only the tests that failed.
fn project_with(scratch: &Path, extra: &str, rerun: bool) -> tempfile::TempDir {
    let script = format!(
        r#"echo "run $*" >> "{runs}"
[ -f "{lucky}" ] && exit 0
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
        lucky = scratch.join("lucky").display(),
    );
    let rerun = if rerun {
        "rerun = \"sh tests.sh {tests_space}\"\n"
    } else {
        ""
    };
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"cargo\"\n{rerun}{extra}\n"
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

fn baseline(d: &Daemon) {
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(d, "baseline green", |s| s["green"]["tx"] == 1);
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

fn reapply_and_land(d: &Daemon, of: u64, agent: &str) -> Result<Value, Value> {
    let again = d.ok(
        "reapply",
        json!({"project": "demo", "tx": of, "agent": agent}),
    );
    let folder = again["folder"].as_str().unwrap().to_string();
    let r = d.call(
        "land",
        json!({"folder": folder, "agent": agent, "motive": "otra vez"}),
    );
    if r["ok"] == true {
        Ok(r["result"].clone())
    } else {
        Err(r["error"].clone())
    }
}

// ---- 1. receipts that kept a false green ----

#[test]
fn a_content_that_comes_back_after_its_reversion_is_never_green_by_receipt() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project_with(scratch.path(), "", false).path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    // The tests pass by luck (an unstable test) while the defect is still in the content: the gate lets it in.
    std::fs::write(scratch.path().join("lucky"), "").unwrap();
    let back = reapply_and_land(&d, n, "a1").expect("the gate saw green tests");
    let back = back["tx"].as_u64().unwrap();
    std::fs::remove_file(scratch.path().join("lucky")).unwrap();
    let before = run_lines(scratch.path()).len();
    d.ok("verify_now", json!({"project": "demo"}));
    // Before F12 the gate's lucky pass was a receipt and the tree was green without a run.
    let s = wait_status(&d, "the second reversion", |s| s["stats"]["reverts"] == 2);
    assert_eq!(s["stats"]["receipts_reused"], 0, "{s}");
    assert!(run_lines(scratch.path()).len() > before, "it really ran");
    assert!(
        s["reverts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["tx"] == back),
        "{s}"
    );
}

fn land_removing(d: &Daemon, agent: &str, rel: &str) -> u64 {
    let (folder, path) = d.start("demo", &format!("quitar de {agent}"), agent);
    std::fs::remove_file(path.join(rel)).unwrap();
    d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": "quita"}),
    )["tx"]
        .as_u64()
        .unwrap()
}

#[test]
fn verify_says_when_a_green_was_by_receipt_and_forget_receipts_makes_it_run_again() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    baseline(&d);
    let c = land_files(&d, "a1", &[("src/f.txt", "fine\n")]);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "green at C", |s| s["green"]["tx"] == c);
    let d_tx = land_files(&d, "a2", &[("src/g.txt", "fine\n")]);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "green at D", |s| s["green"]["tx"] == d_tx);
    // Back to the tree of C: its green is a receipt, with the date of the run it reuses.
    let back = land_removing(&d, "a3", "src/g.txt");
    let runs = run_lines(scratch.path()).len();
    d.ok("verify_now", json!({"project": "demo"}));
    let s = wait_status(&d, "green by receipt", |s| s["green"]["tx"] == back);
    assert_eq!(s["green"]["scope"], "receipt", "{s}");
    assert!(s["green"]["receipt_ms"].as_u64().is_some(), "{s}");
    assert_eq!(run_lines(scratch.path()).len(), runs, "no run");
    // Forgetting the receipts of @C: the next time that tree comes back, the tests run.
    let r = d.ok("verify_forget", json!({"project": "demo", "tx": c}));
    assert_eq!(r["forgotten"], 1);
    std::thread::sleep(Duration::from_millis(5));
    let e_tx = land_files(&d, "a4", &[("src/g.txt", "fine\n")]);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "D again, by receipt", |s| s["green"]["tx"] == e_tx);
    let before = run_lines(scratch.path()).len();
    let f_tx = land_removing(&d, "a5", "src/g.txt");
    d.ok("verify_now", json!({"project": "demo"}));
    let s = wait_status(&d, "C again, by a real run", |s| s["green"]["tx"] == f_tx);
    assert_eq!(s["green"]["scope"], "full", "{s}");
    assert_eq!(run_lines(scratch.path()).len(), before + 1);
    // Without a transaction every receipt is forgotten.
    let all = d.ok("verify_forget", json!({"project": "demo"}));
    assert!(all["forgotten"].as_u64().unwrap() >= 2, "{all}");
}

// ---- 2. the gate for reverted content ----

#[test]
fn the_gate_names_the_failed_test_and_runs_only_what_failed() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    d.import("demo", project(scratch.path(), "").path(), true);
    land_files(&d, "a0", &[("tests/z_test.sh", "exit 0\n")]);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "green", |s| s["green"]["tx"] == 2);
    let n = land_broken(&d, "a1", "c1");
    let revert = verify_until_reverted(&d, n);
    let before = run_lines(scratch.path()).len();
    let e = reapply_and_land(&d, n, "a1").unwrap_err();
    assert_eq!(e["code"], "CheckFailed", "{e}");
    let det = &e["details"];
    assert_eq!(det["reason"], "reverted_content_needs_test", "{e}");
    assert_eq!(det["ran"], "rerun", "{e}");
    assert_eq!(det["tests"], json!(["c1::checks"]), "{e}");
    assert_eq!(det["exit_code"], 1);
    assert_eq!(det["reverted_by"], json!([revert]));
    assert!(
        det["summary"].as_str().unwrap().contains("c1::checks"),
        "{e}"
    );
    assert!(
        det["output_tail"].as_str().unwrap().contains("FAILED"),
        "{e}"
    );
    assert!(e["message"].as_str().unwrap().contains("c1::checks"), "{e}");
    // Not the whole battery: one run, of that test alone.
    let lines = run_lines(scratch.path());
    assert_eq!(lines.len(), before + 1, "{lines:?}");
    assert_eq!(lines.last().unwrap(), "run c1::checks");
}

// ---- 3. touched, dependents and zones ----

#[test]
fn the_verifier_tells_what_the_change_touches_apart_from_what_only_depends_and_which_zones() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let log = scratch.path().join("selection.log");
    let extra = r#"affected = "echo 'pkg/a @dependents pkg/b pkg/c'"
run_affected = "sh sel.sh dep {}"
run_touched = "sh sel.sh touched repeat={repeat} {}"
repeat_touched = 3
full_every = 50

[[zones]]
name = "web"
paths = ["web/**"]
gate = false

[[zones]]
name = "backend"
paths = ["backend/**"]
gate = false
"#;
    let p = project(scratch.path(), extra);
    let script = format!(
        "echo \"$1 $2 $3 $4 | touched=$JIG_TOUCHED dependents=$JIG_DEPENDENTS web=$JIG_ZONE_WEB backend=$JIG_ZONE_BACKEND zones=$JIG_ZONES_TOUCHED\" >> \"{}\"\n",
        log.display()
    );
    std::fs::write(p.path().join("sel.sh"), script).unwrap();
    d.import("demo", p.path(), true);
    baseline(&d);
    land_files(&d, "a1", &[("backend/x.go", "package x\n")]);
    d.ok("verify_now", json!({"project": "demo"}));
    wait_status(&d, "affected run", |s| s["green"]["scope"] == "affected");
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    // The dependents go once; what the change touches goes with the repetition.
    assert!(lines[0].starts_with("dep pkg/b pkg/c"), "{lines:?}");
    assert!(lines[1].starts_with("touched repeat=3 pkg/a"), "{lines:?}");
    for l in &lines {
        assert!(
            l.contains("touched=pkg/a dependents=pkg/b pkg/c web=0 backend=1 zones=backend"),
            "{l}"
        );
    }
}

// ---- 4 and 5. authentication and diagnostics of the repairer ----

fn auth_project(scratch: &Path, script: &str, more: &str) -> tempfile::TempDir {
    project(
        scratch,
        &format!(
            "[repair]\nenabled = true\ncommand = \"sh {}/{script}\"\ntimeout_s = 120\n{more}\n",
            resolvers().display()
        ),
    )
}

fn job(d: &Daemon, of: u64) -> Option<Value> {
    status(d)["repairs"]
        .as_array()?
        .iter()
        .find(|j| j["of"] == of)
        .cloned()
}

fn wait_failed(d: &Daemon, of: u64) -> Value {
    let mut last = Value::Null;
    let reached = wait_until(LONG, || {
        last = job(d, of).unwrap_or(Value::Null);
        last["status"] == "failed"
    });
    assert!(reached, "{last} / {}", status(d));
    last
}

#[cfg(unix)]
fn token_file(dir: &Path, mode: u32) -> PathBuf {
    let path = dir.join("oauth-token");
    std::fs::write(&path, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[cfg(unix)]
/// Every file under `dir` that holds `needle`.
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p)
                .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
            {
                found.push(p);
            }
        }
    }
    found
}

#[cfg(unix)]
#[test]
fn the_token_file_reaches_the_command_and_is_struck_out_of_everything_jig_keeps() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let token = token_file(scratch.path(), 0o600);
    let p = auth_project(
        scratch.path(),
        "fake-repair-auth.sh",
        &format!("auth_token_file = \"{}\"", token.display()),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_failed(&d, n);
    // The command got the token (its length is in the output) and jig said why it still failed.
    assert_eq!(j["reason"], "auth", "{j}");
    assert!(
        j["line"].as_str().unwrap().contains("auth_token_file"),
        "{j}"
    );
    let diag = &j["attempts"][0]["diag"];
    assert_eq!(diag["auth_failure"], true, "{j}");
    assert!(
        diag["output_tail"]
            .as_str()
            .unwrap()
            .contains(&format!("len={}", TOKEN.len())),
        "{j}"
    );
    assert!(
        diag["output_tail"]
            .as_str()
            .unwrap()
            .contains("[secreto tachado]")
    );
    // The secret is nowhere: not in the job, the panel, the activity log, nor any file of jig's home or work.
    let all = status(&d).to_string();
    assert!(!all.contains(TOKEN), "panel leaks the token");
    assert!(
        files_holding(d.home.path(), TOKEN).is_empty(),
        "{:?}",
        files_holding(d.home.path(), TOKEN)
    );
    assert!(
        files_holding(d.work.path(), TOKEN).is_empty(),
        "{:?}",
        files_holding(d.work.path(), TOKEN)
    );
}

#[cfg(unix)]
#[test]
fn a_token_file_open_to_others_is_refused_without_saying_what_it_holds() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let token = token_file(scratch.path(), 0o644);
    let p = auth_project(
        scratch.path(),
        "fake-repair-auth.sh",
        &format!("auth_token_file = \"{}\"", token.display()),
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_failed(&d, n);
    assert_eq!(j["reason"], "auth_token_file", "{j}");
    assert!(j["detail"].as_str().unwrap().contains("600"), "{j}");
    assert!(!j.to_string().contains(TOKEN));
    assert!(files_holding(d.home.path(), TOKEN).is_empty());
}

#[test]
fn a_failed_repair_keeps_a_small_diagnostic_even_without_keep_failed() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = auth_project(
        scratch.path(),
        "fake-repair-silent.sh",
        "keep_failed = false",
    );
    d.import("demo", p.path(), true);
    baseline(&d);
    let n = land_broken(&d, "a1", "c1");
    verify_until_reverted(&d, n);
    let j = wait_failed(&d, n);
    let diag = &j["attempts"][0]["diag"];
    assert_eq!(diag["exit_code"], 3, "{j}");
    assert_eq!(diag["cost_usd"], 0.37, "{j}");
    assert_eq!(diag["auth_failure"], false);
    let tail = diag["output_tail"].as_str().unwrap();
    assert!(
        tail.contains("primera línea") && tail.contains("boom"),
        "{tail}"
    );
    assert_eq!(j["reason"], "command_failed");
    // The package is gone, the diagnostic is not.
    let dir = d.work.path().join("demo").join(".resolve");
    assert!(!dir.is_dir() || std::fs::read_dir(dir).unwrap().next().is_none());
}
