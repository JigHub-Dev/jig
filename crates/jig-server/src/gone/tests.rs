//! Over a real socket closed half way: what was being computed for it stops.

use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::answer::tests::{Fx, ask};

const LANDS: u64 = 30;
/// The least changes the history has to have for a half done walk to be told from a whole one.
const CHANGES: u64 = 15;

/// A project `p` with at least [`CHANGES`] changes and no mirror yet.
fn fixture() -> Fx {
    let fx = Fx::start_unbuilt(16, Duration::from_secs(60));
    for n in 1..LANDS {
        let folder = fx.ok(
            "start",
            json!({"project": "p", "task": format!("t{n}"), "agent": "a"}),
        );
        let path = std::path::Path::new(folder["path"].as_str().unwrap());
        std::fs::write(path.join(format!("n{n}.txt")), format!("{n}\n")).unwrap();
        fx.ok(
            "land",
            json!({"folder": folder["folder"], "agent": "a", "motive": "m"}),
        );
        fx.ok("release", json!({"folder": folder["folder"], "agent": "a"}));
    }
    let log = fx.ok("log", json!({"project": "p"}));
    assert!(log["tip"].as_u64() >= Some(CHANGES), "{}", log["tip"]);
    fx
}

fn settled_steps(fx: &Fx) -> u64 {
    std::thread::sleep(Duration::from_millis(600));
    let seen = fx.server.stop_probe.steps.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        fx.server.stop_probe.steps.load(Ordering::SeqCst),
        seen,
        "still computing"
    );
    seen
}

fn hang_up_on(fx: &Fx, op: &str, args: Value) {
    fx.server.stop_probe.steps.store(0, Ordering::SeqCst);
    fx.server.stop_probe.delay_ms.store(200, Ordering::SeqCst);
    let mut stream = UnixStream::connect(&fx.socket).unwrap();
    ask(&mut stream, op, args);
    let started = Instant::now();
    while fx.server.stop_probe.steps.load(Ordering::SeqCst) < 3 {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{op} never ran"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(stream);
    let seen = settled_steps(fx);
    assert!(seen < 10, "{op}: {seen} steps after its caller left");
    fx.server.stop_probe.delay_ms.store(0, Ordering::SeqCst);
}

#[test]
fn what_is_computed_for_a_socket_that_closes_stops() {
    let fx = fixture();
    hang_up_on(&fx, "git_mirror", json!({"project": "p", "sync": true}));
    let mirror = fx.ok("git_mirror", json!({"project": "p"}));
    assert_eq!(mirror["exported_up_to"], 0, "{mirror}");
    hang_up_on(
        &fx,
        "git_index",
        json!({"project": "p", "origin": "0000000"}),
    );
    hang_up_on(&fx, "git_bundle", json!({"project": "p"}));
    // Nothing is left half done: whoever stays is served.
    let bundle = fx.ok("git_bundle", json!({"project": "p"}));
    assert!(bundle["tip"].as_u64() >= Some(CHANGES), "{}", bundle["tip"]);
    hang_up_on(
        &fx,
        "git_mirror",
        json!({"project": "p", "known_of": ["0".repeat(40)]}),
    );
}
