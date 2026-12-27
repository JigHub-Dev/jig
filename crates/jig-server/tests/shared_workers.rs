//! The background work of all projects shares a few threads: a long battery in one project leaves the
//! repairs and approvals of another going, and its verification runs as soon as the battery ends (one
//! battery at a time on the machine).

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

/// Real batteries and a repair run here, so it takes some seconds.
const LONG: Duration = Duration::from_secs(90);

/// A project whose battery says it is running and then waits for `go` (two minutes at most).
fn slow_project(scratch: &Path) -> tempfile::TempDir {
    let script = format!(
        r#": > "{running}"
i=0
while [ ! -e "{go}" ]; do
  i=$((i+1)); [ $i -gt 1200 ] && exit 1
  sleep 0.1
done
"#,
        running = scratch.join("running").display(),
        go = scratch.join("go").display()
    );
    let toml = "[commands]\ntest = \"sh slow.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\n";
    synthetic_project(&[("jig.toml", toml), ("slow.sh", &script)])
}

/// A project with a battery that fails while a source says BREAK, a repairer to ask by hand and a zone
/// that needs a person.
fn busy_project() -> tempfile::TempDir {
    let script = r#"names="$*"
if [ -z "$names" ]; then
  for f in tests/*_test.sh; do
    [ -f "$f" ] && names="$names $(basename "$f" _test.sh)::checks"
  done
fi
fail=0
for n in $names; do
  f="tests/${n%%::*}_test.sh"
  [ -f "$f" ] || continue
  if ! sh "$f" >/dev/null 2>&1; then
    echo "test $n ... FAILED"; echo "---- $n stdout ----"
    echo "thread '$n' panicked at $f:1:1:"; fail=1
  fi
done
exit $fail
"#;
    let repairer: PathBuf =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers/fake-repair-good.sh");
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nmax_search_runs = 40\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {{tests_space}}\"\n[repair]\nenabled = false\ncommand = \"sh {}\"\ntimeout_s = 120\n[approval]\ncommands = [\"check\"]\n[[approval.zones]]\nname = \"money\"\npaths = [\"money/**\"]\n",
        repairer.display()
    );
    synthetic_project(&[
        ("jig.toml", &toml),
        ("tests.sh", script),
        ("money/ledger.txt", "one\n"),
    ])
}

fn status(d: &Daemon, project: &str) -> Value {
    d.ok("verify_status", json!({"project": project}))
}

fn verified(d: &Daemon, project: &str, tx: u64) -> bool {
    status(d, project)["green"]["tx"] == tx
}

#[test]
fn a_long_battery_leaves_other_projects_repaired_and_approved_and_verified_right_after() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let (slow, busy) = (slow_project(scratch.path()), busy_project());
    d.import("slow", slow.path(), false);
    d.import("demo", busy.path(), true);

    d.ok("verify_now", json!({"project": "demo"}));
    assert!(
        wait_until(LONG, || verified(&d, "demo", 1)),
        "{}",
        status(&d, "demo")
    );
    let (folder, path) = d.start("demo", "break it", "a1");
    write(&path, "src/c1.txt", "BREAK\n");
    write(
        &path,
        "tests/c1_test.sh",
        "if grep -q BREAK src/c1.txt; then exit 1; fi\n",
    );
    let broken = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "add c1"}),
    )["tx"]
        .as_u64()
        .unwrap();
    d.ok("verify_now", json!({"project": "demo"}));
    assert!(
        wait_until(LONG, || status(&d, "demo")["reverts"]
            .as_array()
            .is_some_and(|r| r.iter().any(|v| v["tx"] == broken))),
        "{}",
        status(&d, "demo")
    );

    d.ok("verify_now", json!({"project": "slow"}));
    let running = scratch.path().join("running");
    assert!(wait_until(LONG, || running.exists()));

    // Asked for while the other battery runs: it waits for its turn.
    d.ok("verify_now", json!({"project": "demo"}));

    d.ok(
        "repair",
        json!({"project": "demo", "tx": broken, "once": true}),
    );
    assert!(
        wait_until(LONG, || status(&d, "demo")["repairs"]
            .as_array()
            .is_some_and(|r| r
                .iter()
                .any(|j| j["of"] == broken && j["status"] == "entered"))),
        "{}",
        status(&d, "demo")
    );

    let (folder, path) = d.start("demo", "money", "a2");
    write(&path, "money/ledger.txt", "one\ntwo\n");
    let held = d.ok(
        "land",
        json!({"folder": folder, "agent": "a2", "motive": "add a line"}),
    );
    assert_eq!(held["pending"], true, "{held}");
    d.ok(
        "approve",
        json!({"project": "demo", "id": held["approval"], "by": "ana"}),
    );
    let tip = d.tip("demo");
    assert!(!verified(&d, "demo", tip), "{}", status(&d, "demo"));
    assert!(!scratch.path().join("go").exists());

    std::fs::write(scratch.path().join("go"), "").unwrap();
    assert!(
        wait_until(LONG, || verified(&d, "slow", 1)),
        "{}",
        status(&d, "slow")
    );
    assert!(
        wait_until(LONG, || verified(&d, "demo", tip)),
        "{}",
        status(&d, "demo")
    );
}
