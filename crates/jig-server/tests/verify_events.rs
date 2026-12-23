//! The `verify_finished` event of the diary: every way a run ends says so, with its trunk, change,
//! result and duration, for whoever follows the diary instead of asking `verify_status` over and over.

mod common;

use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

fn finished(d: &Daemon) -> Vec<Value> {
    d.ok(
        "events",
        json!({"project": "demo", "after": 0, "limit": 1000}),
    )["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "verify_finished")
        .cloned()
        .collect()
}

fn next(d: &Daemon, result: &str) -> Value {
    let mut found = None;
    let reached = wait_until(Duration::from_secs(60), || {
        found = finished(d).into_iter().find(|e| e["result"] == result);
        found.is_some()
    });
    assert!(reached, "no {result}: {:?}", finished(d));
    found.unwrap()
}

#[test]
fn a_run_that_passes_fails_or_is_cancelled_says_so_in_the_diary() {
    let script = "if [ -f src/bad.txt ]; then echo 'test bad::one ... FAILED'; exit 1; fi\nif [ -f src/slow.txt ]; then sleep 120; fi\n";
    let toml = "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nmode = \"continuous\"\npoll_ms = 50\nmin_pause_s = 0\n";
    let p = synthetic_project(&[("jig.toml", toml), ("tests.sh", script)]);
    let d = Daemon::launch();
    d.import("demo", p.path(), true);
    let land = |task: &str, file: &str| {
        let (folder, path) = d.start("demo", task, "a1");
        write(&path, file, "x\n");
        d.ok(
            "land",
            json!({"folder": folder, "agent": "a1", "motive": task}),
        );
        d.ok("release", json!({"folder": folder, "agent": "a1"}));
    };
    let shape = |e: &Value, ok: Value, tx: u64| {
        assert_eq!(e["ok"], ok, "{e}");
        assert_eq!(e["trunk"], "principal", "{e}");
        assert_eq!(e["tx"], tx, "{e}");
        assert_eq!(e["tip"], tx, "{e}");
        assert!(e["duration_ms"].is_u64(), "{e}");
    };

    shape(&next(&d, "pass"), json!(true), 1);
    land("rompe", "src/bad.txt");
    shape(&next(&d, "fail"), json!(false), 2);

    // The verifier reverts @2 on its own; the next run that hangs is the one to cancel.
    let settled = wait_until(Duration::from_secs(60), || {
        let s = d.ok("verify_status", json!({"project": "demo"}));
        s["green"]["tx"] == 3 && s["running"].is_null()
    });
    assert!(settled, "{:?}", finished(&d));
    land("lento", "src/slow.txt");
    let running = wait_until(Duration::from_secs(60), || {
        let s = d.ok("verify_status", json!({"project": "demo"}));
        s["running"]["tip"] == 4
    });
    assert!(running, "the slow run never started");
    std::thread::sleep(Duration::from_millis(300));
    d.ok("verify_cancel", json!({"project": "demo"}));
    let cancelled = next(&d, "cancel");
    // Neither passed nor failed: whoever only reads `ok` must not take it for a failure.
    shape(&cancelled, Value::Null, 4);
    assert!(
        cancelled["duration_ms"].as_u64() >= Some(200),
        "{cancelled}"
    );
}
